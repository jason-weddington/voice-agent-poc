//! Embedded Talos harness [`LlmClient`] adapter backed by upstream
//! `harness::ollama::OllamaBackend` native streaming, Streamable HTTP MCP tool
//! support, optional allowlisted Python script execution (`run_script`),
//! barge-in reconciliation, and Tier-3 prose compaction.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use harness::anthropic::AnthropicBackend;
use harness::bedrock::{BedrockBackend, map_model_id as map_bedrock_model_id};
use harness::engine::{
    EngineEvent, EngineEventSink, LoopOutcome, Persistence, RunConfig, RunResult, StopPolicy,
    run_id, run_turn, should_compact,
};
use harness::exec::{ChangeObserver, TreeObservation};
use harness::mcp::connect_and_register;
pub use harness::mcp::{McpConnectReport, McpServerConfig};
pub use harness::model::Effort;
use harness::model::{
    BackendError, CancelSignal, ContentBlock, Message, ModelBackend, SamplingParams, TerminalKind,
    TransientKind, TurnRequest, UserBlock,
};
pub use harness::ollama::ThinkLevel;
use harness::ollama::{KeepAlive, OllamaBackend, resolve_context_length};
use harness::openrouter::{OPENROUTER_BASE_URL, OpenRouterBackend};
use harness::run_record::{
    BudgetConsumed, BudgetLimits, Budgets, Disposition, DurableFacts, FailureMode, Phase,
    ProjectConfig, RunRecord, SCHEMA_VERSION, Task,
};
use harness::store::{RunStore, SqliteRunStore, StoreError};
use harness::time::format_rfc3339;
use harness::tool::{StubOffloadSink, Tool, ToolCtx, ToolRegistry, ToolResult};
use harness::tools::list_files::ListFilesTool;
use harness::tools::read_file::{NumberedReadFileTool, READ_FILE_TOOL_NAME};
use harness::workspace::Workspace;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};
use tokio::sync::{mpsc as tokio_mpsc, watch};
use voice_core::ports::{CancelCheck, LlmClient, PortError};
use voice_core::{ChatMessage, ChatRole, Language, ResponderEvent, TurnId};

use super::ollama::{
    DEFAULT_KEEP_ALIVE, DEFAULT_OLLAMA_BASE_URL, DEFAULT_OLLAMA_MODEL, DEFAULT_SYSTEM_PROMPT,
    format_effective_system_prompt,
};
use super::reply_language::with_reply_language;
use super::router::{
    ConfidenceGatedRouter, EscalationRouter, OllamaBinaryClassifier, OllamaRouterConfig,
    RouteDecision, RouteSource, RouterConfig, RoutingInput, RoutingOutcome,
};
use super::script_tool::{RUN_SCRIPT_TOOL_NAME, RunScriptConfig, RunScriptTool};
use super::search_files::{SEARCH_FILES_TOOL_NAME, SearchFilesTool};
use super::vamp::{
    ClassifiedVampEvent, FRONTIER_AFTER_VAMP_INSTRUCTION, FrontierEvent, OllamaVampConfig,
    OllamaVampGenerator, VampConfig, VampCoordinator, VampPromptKind, VampTriggerMode,
    VampTurnOutcome, VampUtterance,
};

/// Default Ollama context-window cap (`num_ctx`) pinned when [`TalosConfig::num_ctx`] is `None`.
pub const DEFAULT_TALOS_NUM_CTX: u32 = 32_768;

/// Default maximum engine tool-loop iterations per conversational turn.
pub const DEFAULT_TALOS_MAX_ITERATIONS: u32 = 8;

/// Default prompt-occupancy percentage threshold that triggers proactive Tier-3 compaction.
pub const DEFAULT_TALOS_COMPACT_THRESHOLD_PCT: u64 = 75;

/// Default minimum number of recent messages preserved intact during Tier-3 prose compaction.
pub const DEFAULT_TALOS_COMPACT_KEEP_RECENT_MESSAGES: usize = 12;

/// Default timeout for connecting and discovering tools on each configured MCP server.
pub const DEFAULT_TALOS_MCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Default `SqliteRunStore` session identifier used as the `task_id` key.
pub const DEFAULT_TALOS_SESSION_ID: &str = "voice-session";

/// Concise spoken notice emitted (and never persisted) when a frontier turn fails open
/// to the local Ollama model.
pub const FRONTIER_FALLBACK_NOTE: &str = "Switching to the local model.";

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(30);
const CANCEL_POLL_SLICE: Duration = Duration::from_millis(10);
const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;
const MAX_RESPONSE_BODY_BYTES: usize = 1024 * 1024;
const MAX_WORKSPACE_SUMMARY_CHARS: usize = 2048;
const CANCELLED_BACKEND_MSG: &str = "turn cancelled by barge-in";
const SUMMARY_USER_PREFIX: &str = "[Conversation summary of earlier turns]\n";
const SUMMARY_ASSISTANT_ACK: &str =
    "Understood. I have the context from our earlier conversation and will continue naturally.";
const COMPACT_SYSTEM_PROMPT: &str = "Summarize the earlier conversation turns into concise, factual prose preserving key user preferences, decisions, facts, and tool outcomes. Reply with the summary only.";

/// Escalation mode controlling whether turns stay local, route automatically, or always escalate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrontierMode {
    /// Run every turn directly on local Ollama with zero router or vamp calls.
    #[default]
    Off,
    /// Skip routing and run every turn on the frontier provider with latency-gated vamps.
    Always,
    /// Route each turn via [`ConfidenceGatedRouter`], racing an immediate neutral vamp on frontier turns.
    Auto,
}

impl FrontierMode {
    /// Returns the canonical lowercase spelling of this mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Always => "always",
            Self::Auto => "auto",
        }
    }
}

impl fmt::Display for FrontierMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FrontierMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let normalized = s.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "off" => Ok(Self::Off),
            "always" => Ok(Self::Always),
            "auto" => Ok(Self::Auto),
            _ => Err(format!(
                "invalid FrontierMode `{s}`; expected off, always, or auto"
            )),
        }
    }
}

/// Upstream `harness` provider backing escalated frontier turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrontierProvider {
    /// AWS Bedrock via `harness::bedrock::BedrockBackend`.
    #[default]
    Bedrock,
    /// Anthropic Messages API via `harness::anthropic::AnthropicBackend`.
    Anthropic,
    /// `OpenRouter` Chat Completions API via `harness::openrouter::OpenRouterBackend`.
    #[serde(rename = "openrouter")]
    OpenRouter,
    /// Remote or cloud Ollama via `harness::ollama::OllamaBackend`.
    Ollama,
}

impl FrontierProvider {
    /// Returns the canonical lowercase spelling of this provider.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bedrock => "bedrock",
            Self::Anthropic => "anthropic",
            Self::OpenRouter => "openrouter",
            Self::Ollama => "ollama",
        }
    }

    const fn error_label(self) -> &'static str {
        match self {
            Self::Bedrock => "Bedrock",
            Self::Anthropic => "Anthropic",
            Self::OpenRouter => "OpenRouter",
            Self::Ollama => "Ollama",
        }
    }
}

impl fmt::Display for FrontierProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FrontierProvider {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let normalized = s.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "bedrock" => Ok(Self::Bedrock),
            "anthropic" => Ok(Self::Anthropic),
            "openrouter" => Ok(Self::OpenRouter),
            "ollama" => Ok(Self::Ollama),
            _ => Err(format!(
                "invalid FrontierProvider `{s}`; expected bedrock, anthropic, openrouter, or ollama"
            )),
        }
    }
}

/// Configuration for multi-provider frontier escalation, routing, and parallel local vamps.
#[derive(Clone, PartialEq)]
pub struct FrontierConfig {
    /// Escalation mode (`Off`, `Always`, or `Auto`).
    pub mode: FrontierMode,
    /// Upstream `harness` provider used for frontier turns.
    pub provider: FrontierProvider,
    /// Provider model identifier (canonical Bedrock name when `provider == Bedrock`).
    pub model: String,
    /// Optional reasoning effort passed via `RunConfig::with_effort` on frontier turns only.
    pub effort: Option<Effort>,
    /// Optional explicit API base URL override (disallowed on Bedrock).
    pub base_url: Option<String>,
    /// Optional explicit API key / bearer token (required on Anthropic, disallowed on Bedrock).
    pub api_key: Option<String>,
    /// Stage 2 confidence-gated routing policy used when `mode == Auto`.
    pub router: RouterConfig,
    /// Local Ollama classifier configuration used when `mode == Auto`.
    pub ollama_router: OllamaRouterConfig,
    /// Timing and token-budget settings for parallel local vamps and tool status beats.
    pub vamp: VampConfig,
}

impl Default for FrontierConfig {
    fn default() -> Self {
        Self {
            mode: FrontierMode::Off,
            provider: FrontierProvider::Bedrock,
            model: String::new(),
            effort: Some(Effort::Low),
            base_url: None,
            api_key: None,
            router: RouterConfig::default(),
            ollama_router: OllamaRouterConfig::default(),
            vamp: VampConfig::default(),
        }
    }
}

impl fmt::Debug for FrontierConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrontierConfig")
            .field("mode", &self.mode)
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("effort", &self.effort)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("router", &self.router)
            .field("ollama_router", &self.ollama_router)
            .field("vamp", &self.vamp)
            .finish()
    }
}

impl FrontierConfig {
    /// Validates frontier settings fail-closed when `mode != FrontierMode::Off`.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] when `mode != Off` and the model is blank, `vamp` (or
    /// `router`/`ollama_router` under [`FrontierMode::Auto`]) is invalid, `base_url` is malformed
    /// or contains whitespace/query/fragment/userinfo, `api_key` is blank when set, or
    /// provider-specific rules are violated (unknown Bedrock canonical model, any Bedrock
    /// `base_url` or `api_key`, or missing Anthropic `api_key`).
    pub fn validate(&self) -> Result<(), PortError> {
        if self.mode == FrontierMode::Off {
            return Ok(());
        }

        let model = self.model.trim();
        if model.is_empty() {
            return Err(PortError::Failed(
                "FrontierConfig model must not be empty when frontier mode is enabled".to_owned(),
            ));
        }

        self.vamp.validate()?;
        if self.mode == FrontierMode::Auto {
            self.router.validate()?;
            self.ollama_router.validate()?;
        }

        if let Some(raw_url) = &self.base_url {
            let _url: Url = validate_frontier_base_url(raw_url)?;
        }

        if let Some(key) = &self.api_key
            && key.trim().is_empty()
        {
            return Err(PortError::Failed(
                "FrontierConfig api_key must not be blank when specified".to_owned(),
            ));
        }

        match self.provider {
            FrontierProvider::Bedrock => {
                if map_bedrock_model_id(model).is_none() {
                    return Err(PortError::Failed(format!(
                        "FrontierConfig Bedrock model `{model}` is not supported"
                    )));
                }
                if self.base_url.is_some() {
                    return Err(PortError::Failed(
                        "FrontierConfig base_url is not allowed for Bedrock".to_owned(),
                    ));
                }
                if self.api_key.is_some() {
                    return Err(PortError::Failed(
                        "FrontierConfig api_key is not allowed for Bedrock".to_owned(),
                    ));
                }
            }
            FrontierProvider::Anthropic => {
                let has_key = self
                    .api_key
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|key| !key.is_empty());
                if !has_key {
                    return Err(PortError::Failed(
                        "FrontierConfig api_key is required for Anthropic".to_owned(),
                    ));
                }
            }
            FrontierProvider::OpenRouter | FrontierProvider::Ollama => {}
        }

        Ok(())
    }
}

fn validate_frontier_base_url(raw_url: &str) -> Result<Url, PortError> {
    if raw_url.is_empty() {
        return Err(PortError::Failed(
            "FrontierConfig base_url must not be empty".to_owned(),
        ));
    }
    if raw_url.chars().any(char::is_whitespace) {
        return Err(PortError::Failed(
            "FrontierConfig base_url must not contain whitespace".to_owned(),
        ));
    }
    let after_scheme = raw_url
        .strip_prefix("http://")
        .or_else(|| raw_url.strip_prefix("https://"))
        .ok_or_else(|| {
            PortError::Failed(
                "FrontierConfig base_url must start with \"http://\" or \"https://\"".to_owned(),
            )
        })?;
    if after_scheme.starts_with(['/', '?', '#', ':']) {
        return Err(PortError::Failed(
            "FrontierConfig base_url must contain a valid host".to_owned(),
        ));
    }
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if authority.contains('@') {
        return Err(PortError::Failed(
            "FrontierConfig base_url must not contain URL userinfo".to_owned(),
        ));
    }
    let url = Url::parse(raw_url)
        .map_err(|err| PortError::Failed(format!("FrontierConfig base_url is invalid: {err}")))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none_or(str::is_empty) {
        return Err(PortError::Failed(
            "FrontierConfig base_url must contain a valid host".to_owned(),
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(PortError::Failed(
            "FrontierConfig base_url must not contain a query string or fragment".to_owned(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(PortError::Failed(
            "FrontierConfig base_url must not contain URL userinfo".to_owned(),
        ));
    }
    Ok(url)
}

/// Model tier that ultimately executed a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutedTier {
    /// Local Ollama executed the turn.
    Local,
    /// Configured frontier provider executed the turn.
    Frontier,
}

/// Terminal status recorded in [`EscalationTurnTelemetry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationTurnOutcome {
    /// Turn finished cleanly.
    Completed,
    /// Turn was cancelled cooperatively by barge-in.
    Cancelled,
    /// Turn ended with an error.
    Failed,
}

/// Per-turn escalation routing, vamp, fallback, and outcome telemetry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EscalationTurnTelemetry {
    /// Numeric turn identifier from `TurnId::get()`.
    pub turn_id: u64,
    /// Configured [`FrontierMode`] for this turn.
    pub mode: FrontierMode,
    /// Stage 1 / Stage 2 routing decision when `mode == Auto`.
    pub route: Option<RoutingOutcome>,
    /// Tier that actually executed the turn (`None` if cancelled/failed before execution).
    pub executed_tier: Option<ExecutedTier>,
    /// Configured frontier provider when the turn entered the frontier path.
    pub frontier_provider: Option<FrontierProvider>,
    /// Model tag executed for the final tier (`None` if no tier executed).
    pub executed_model: Option<String>,
    /// Number of preceding turns passed to the Stage 2 router in `Auto` mode.
    pub router_recent_turns_count: Option<usize>,
    /// Whether a bounded `AGENTS.md` workspace summary was attached for routing.
    pub router_workspace_summary_attached: bool,
    /// Terminal outcome of the turn.
    pub outcome: EscalationTurnOutcome,
    /// Redacted error message when `outcome == Failed`.
    pub error: Option<String>,
    /// Spoken local vamp utterances emitted during the turn (telemetry only).
    pub vamp_utterances: Vec<VampUtterance>,
    /// Redacted fail-open diagnostics recorded during local vamp generation.
    pub vamp_warnings: Vec<String>,
    /// `true` when the initial neutral opener vamp was suppressed by fast frontier output.
    pub initial_vamp_suppressed: bool,
    /// `true` when a transient frontier failure fell back to local Ollama.
    pub fell_back_to_local: bool,
    /// Redacted reason describing why fallback to local Ollama occurred.
    pub fallback_reason: Option<String>,
}

impl EscalationTurnTelemetry {
    const fn new(turn_id: TurnId, mode: FrontierMode) -> Self {
        Self {
            turn_id: turn_id.get(),
            mode,
            route: None,
            executed_tier: None,
            frontier_provider: None,
            executed_model: None,
            router_recent_turns_count: None,
            router_workspace_summary_attached: false,
            outcome: EscalationTurnOutcome::Failed,
            error: None,
            vamp_utterances: Vec::new(),
            vamp_warnings: Vec::new(),
            initial_vamp_suppressed: false,
            fell_back_to_local: false,
            fallback_reason: None,
        }
    }

    fn apply_vamp_outcome(&mut self, vamp: VampTurnOutcome) {
        self.vamp_utterances = vamp.vamp_utterances;
        self.vamp_warnings = vamp.vamp_warnings;
        self.initial_vamp_suppressed = vamp.initial_vamp_suppressed;
    }

    fn redact(&mut self, secrets: &[String]) {
        if let Some(model) = self.executed_model.as_deref() {
            self.executed_model = Some(redact_text(model, secrets));
        }
        if let Some(err) = self.error.as_deref() {
            self.error = Some(redact_text(err, secrets));
        }
        if let Some(reason) = self.fallback_reason.as_deref() {
            self.fallback_reason = Some(redact_text(reason, secrets));
        }
        for utterance in &mut self.vamp_utterances {
            utterance.text = redact_text(&utterance.text, secrets);
            match &mut utterance.kind {
                VampPromptKind::NeutralOpener { user_utterance } => {
                    *user_utterance = redact_text(user_utterance, secrets);
                }
                VampPromptKind::ToolStatusBeat {
                    tool_name,
                    tool_summary,
                } => {
                    *tool_name = redact_text(tool_name, secrets);
                    if let Some(summary) = tool_summary.as_deref() {
                        *tool_summary = Some(redact_text(summary, secrets));
                    }
                }
            }
        }
        for warning in &mut self.vamp_warnings {
            *warning = redact_text(warning, secrets);
        }
        if let Some(route) = self.route.as_mut()
            && let Some(detail) = route.detail.as_deref()
        {
            route.detail = Some(redact_text(detail, secrets));
        }
    }
}

fn collect_redaction_secrets(config: &TalosConfig) -> Vec<String> {
    let mut secrets = Vec::new();
    let mut push_secret = |raw: &str| {
        if !raw.is_empty() {
            secrets.push(raw.to_owned());
        }
        let trimmed = raw.trim();
        if !trimmed.is_empty() && trimmed != raw {
            secrets.push(trimmed.to_owned());
        }
    };

    if let TalosProvider::Anthropic(provider) = &config.provider {
        push_secret(&provider.api_key);
    }
    if let Some(api_key) = config.frontier.api_key.as_deref() {
        push_secret(api_key);
    }
    for server in &config.mcp_servers {
        if let Some(token) = server.bearer_token.as_deref() {
            push_secret(token);
        }
        for (_, value) in &server.headers {
            push_secret(value);
        }
    }

    secrets
        .sort_unstable_by(|left, right| right.len().cmp(&left.len()).then_with(|| left.cmp(right)));
    secrets.dedup();
    secrets
}

fn redact_text(text: &str, secrets: &[String]) -> String {
    let mut redacted = text.to_owned();
    for secret in secrets {
        if !secret.is_empty() && redacted.contains(secret.as_str()) {
            redacted = redacted.replace(secret.as_str(), "<redacted>");
        }
    }
    redacted
}

fn redact_port_error(err: PortError, secrets: &[String]) -> PortError {
    match err {
        PortError::Cancelled => PortError::Cancelled,
        PortError::Unavailable(msg) => PortError::Unavailable(redact_text(&msg, secrets)),
        PortError::AuthRefused(msg) => PortError::AuthRefused(redact_text(&msg, secrets)),
        PortError::UnknownModel(msg) => PortError::UnknownModel(redact_text(&msg, secrets)),
        PortError::Failed(msg) => PortError::Failed(redact_text(&msg, secrets)),
    }
}

/// Configuration for a primary model served by the Anthropic Messages API.
#[derive(Clone, PartialEq, Eq)]
pub struct AnthropicProviderConfig {
    /// Model name sent verbatim to Anthropic.
    pub model: String,
    /// Reasoning effort, low by default.
    pub effort: Effort,
    /// API key provided by the caller.
    pub api_key: String,
}

impl Default for AnthropicProviderConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            effort: Effort::Low,
            api_key: String::new(),
        }
    }
}

impl fmt::Debug for AnthropicProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicProviderConfig")
            .field("model", &self.model)
            .field("effort", &self.effort)
            .finish_non_exhaustive()
    }
}

/// Provider for the ordinary conversation path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TalosProvider {
    /// Local or self-hosted Ollama.
    #[default]
    Ollama,
    /// Anthropic Messages API.
    Anthropic(AnthropicProviderConfig),
}

/// Configuration for [`TalosLlmClient`].
#[derive(Debug, Clone)]
pub struct TalosConfig {
    /// Provider used for the main conversation.
    pub provider: TalosProvider,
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
    /// Reasoning depth sent via Ollama's `think` field (defaults to [`ThinkLevel::Off`]).
    pub think: ThinkLevel,
    /// Explicit context-window size (`options.num_ctx`); `None` probes `/api/show` and clamps to [`DEFAULT_TALOS_NUM_CTX`].
    pub num_ctx: Option<u32>,
    /// Persistent session identifier used to key `SqliteRunStore` records.
    pub session_id: String,
    /// Optional SQLite database file path; `None` uses an in-memory `SqliteRunStore`.
    pub store_path: Option<PathBuf>,
    /// Maximum number of model/tool iterations per user turn.
    pub max_iterations: u32,
    /// Prompt-occupancy percentage triggering proactive Tier-3 compaction (`0` disables compaction).
    pub compact_threshold_pct: u64,
    /// Minimum number of trailing messages preserved un-summarized during Tier-3 compaction.
    pub compact_keep_recent_messages: usize,
    /// Streamable HTTP MCP servers connected fail-open at client initialization.
    pub mcp_servers: Vec<McpServerConfig>,
    /// Per-server timeout for MCP handshake and `tools/list` discovery.
    pub mcp_connect_timeout: Duration,
    /// Optional workspace root enabling read-only local tools (`read_file`, `list_files`, `search_files`).
    pub workspace_root: Option<PathBuf>,
    /// Optional allowlisted script directory enabling the direct Python `run_script` tool.
    pub allow_script_dir: Option<PathBuf>,
    /// TCP connection timeout for `warm_up` and Tier-3 summarization (and local vamp setup).
    /// Upstream `harness` streaming turns use `harness::model::CHAT_READ_TIMEOUT`.
    /// Must be non-zero.
    pub connect_timeout: Duration,
    /// Per-read HTTP inactivity timeout for `warm_up` and Tier-3 summarization (and local vamp
    /// setup). Upstream `harness` streaming turns use `harness::model::CHAT_READ_TIMEOUT`.
    /// Must be non-zero.
    pub read_timeout: Duration,
    /// Multi-provider frontier escalation, routing, and local vamp settings.
    pub frontier: FrontierConfig,
}

impl Default for TalosConfig {
    fn default() -> Self {
        Self {
            provider: TalosProvider::default(),
            base_url: DEFAULT_OLLAMA_BASE_URL.to_owned(),
            model: DEFAULT_OLLAMA_MODEL.to_owned(),
            keep_alive: DEFAULT_KEEP_ALIVE.to_owned(),
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_owned(),
            vocabulary: Vec::new(),
            think: ThinkLevel::Off,
            num_ctx: None,
            session_id: DEFAULT_TALOS_SESSION_ID.to_owned(),
            store_path: None,
            max_iterations: DEFAULT_TALOS_MAX_ITERATIONS,
            compact_threshold_pct: DEFAULT_TALOS_COMPACT_THRESHOLD_PCT,
            compact_keep_recent_messages: DEFAULT_TALOS_COMPACT_KEEP_RECENT_MESSAGES,
            mcp_servers: Vec::new(),
            mcp_connect_timeout: DEFAULT_TALOS_MCP_CONNECT_TIMEOUT,
            workspace_root: None,
            allow_script_dir: None,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            read_timeout: DEFAULT_READ_TIMEOUT,
            frontier: FrontierConfig::default(),
        }
    }
}

impl TalosConfig {
    /// Model name for the selected provider.
    #[must_use]
    pub fn active_model(&self) -> &str {
        match &self.provider {
            TalosProvider::Ollama => &self.model,
            TalosProvider::Anthropic(config) => &config.model,
        }
    }

    fn frontier_mode(&self) -> FrontierMode {
        match &self.provider {
            TalosProvider::Ollama => self.frontier.mode,
            TalosProvider::Anthropic(_) => FrontierMode::Off,
        }
    }

    fn provider_name(&self) -> &'static str {
        match &self.provider {
            TalosProvider::Ollama => "Ollama",
            TalosProvider::Anthropic(_) => "Anthropic",
        }
    }

    /// Validates endpoint URL, model metadata, session parameters, and timeouts.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if `base_url` is not a plain `http://` URL with a
    /// non-empty host without whitespace, if `model`, `keep_alive`, or `session_id` is empty,
    /// if `keep_alive` fails to parse as a [`KeepAlive`], if `workspace_root` is `Some` with
    /// an empty path, if `allow_script_dir` fails [`RunScriptConfig::validate`], if Ollama’s `num_ctx`
    /// is `Some(0)`, if `max_iterations` or `compact_keep_recent_messages` is `0`, or if any
    /// timeout is zero.
    pub fn validate(&self) -> Result<(), PortError> {
        match &self.provider {
            TalosProvider::Ollama => self.validate_ollama()?,
            TalosProvider::Anthropic(config) => {
                if config.model.trim().is_empty() {
                    return Err(PortError::Failed(
                        "Anthropic model must not be empty".to_owned(),
                    ));
                }
                if config.api_key.trim().is_empty() {
                    return Err(PortError::Failed(
                        "Anthropic API key must not be empty".to_owned(),
                    ));
                }
            }
        }
        if self.session_id.trim().is_empty() {
            return Err(PortError::Failed(
                "TalosConfig session_id must not be empty".to_owned(),
            ));
        }
        if let Some(root) = &self.workspace_root
            && (root.as_os_str().is_empty() || root.to_str().is_some_and(|s| s.trim().is_empty()))
        {
            return Err(PortError::Failed(
                "TalosConfig workspace_root must not be empty when specified".to_owned(),
            ));
        }
        if let Some(dir) = &self.allow_script_dir {
            RunScriptConfig::new(dir).validate()?;
        }
        if self.max_iterations == 0 {
            return Err(PortError::Failed(
                "TalosConfig max_iterations must be non-zero".to_owned(),
            ));
        }
        if self.compact_keep_recent_messages == 0 {
            return Err(PortError::Failed(
                "TalosConfig compact_keep_recent_messages must be non-zero".to_owned(),
            ));
        }
        if self.mcp_connect_timeout.is_zero() {
            return Err(PortError::Failed(
                "TalosConfig mcp_connect_timeout must be non-zero".to_owned(),
            ));
        }
        if self.connect_timeout.is_zero() {
            return Err(PortError::Failed(
                "TalosConfig connect_timeout must be non-zero".to_owned(),
            ));
        }
        if self.read_timeout.is_zero() {
            return Err(PortError::Failed(
                "TalosConfig read_timeout must be non-zero".to_owned(),
            ));
        }
        if self.frontier_mode() != FrontierMode::Off {
            self.frontier.validate()?;
        }
        Ok(())
    }

    fn validate_ollama(&self) -> Result<(), PortError> {
        if self.num_ctx == Some(0) {
            return Err(PortError::Failed(
                "TalosConfig num_ctx must be non-zero when specified".to_owned(),
            ));
        }
        let trimmed_url = self.base_url.trim();
        let Some(after_scheme) = trimmed_url.strip_prefix("http://") else {
            return Err(PortError::Failed(
                "TalosConfig base_url must start with \"http://\"".to_owned(),
            ));
        };
        let host_part = after_scheme.split('/').next().unwrap_or("");
        if host_part.is_empty() || trimmed_url.chars().any(char::is_whitespace) {
            return Err(PortError::Failed(
                "TalosConfig base_url must contain a valid host without whitespace".to_owned(),
            ));
        }
        if self.model.trim().is_empty() {
            return Err(PortError::Failed(
                "TalosConfig model must not be empty".to_owned(),
            ));
        }
        if self.keep_alive.trim().is_empty() {
            return Err(PortError::Failed(
                "TalosConfig keep_alive must not be empty".to_owned(),
            ));
        }
        let _keep_alive = KeepAlive::from_str(&self.keep_alive).map_err(|err| {
            PortError::Failed(format!("TalosConfig keep_alive is invalid: {err}"))
        })?;
        Ok(())
    }

    /// Returns [`Self::system_prompt`] with a bounded `"Known domain terms: ..."` line
    /// appended when [`Self::vocabulary`] contains at least one normalized term that fits
    /// within [`super::ollama::MAX_LLM_VOCAB_HINT_CHARS`], or [`Self::system_prompt`]
    /// byte-identically otherwise.
    #[must_use]
    pub fn effective_system_prompt(&self) -> String {
        format_effective_system_prompt(&self.system_prompt, &self.vocabulary)
    }
}

enum FrontierBackend {
    Bedrock(BedrockBackend),
    Anthropic(AnthropicBackend),
    OpenRouter(OpenRouterBackend),
    Ollama(OllamaBackend),
}

async fn run_frontier_turn(
    backend: &FrontierBackend,
    tools: &ToolRegistry,
    tool_ctx: &ToolCtx,
    run_config: &RunConfig,
    persistence: &Persistence,
) -> Result<RunResult, StoreError> {
    match backend {
        FrontierBackend::Bedrock(inner) => {
            run_turn(inner, tools, tool_ctx, run_config, persistence).await
        }
        FrontierBackend::Anthropic(inner) => {
            run_turn(inner, tools, tool_ctx, run_config, persistence).await
        }
        FrontierBackend::OpenRouter(inner) => {
            run_turn(inner, tools, tool_ctx, run_config, persistence).await
        }
        FrontierBackend::Ollama(inner) => {
            run_turn(inner, tools, tool_ctx, run_config, persistence).await
        }
    }
}

fn build_frontier_backend(
    frontier: &FrontierConfig,
    local_base_url: &str,
    keep_alive: &KeepAlive,
) -> Result<FrontierBackend, PortError> {
    let model = frontier.model.trim();
    match frontier.provider {
        FrontierProvider::Bedrock => {
            let mut backend = BedrockBackend::new(model).map_err(PortError::Failed)?;
            if let Some(effort) = frontier.effort {
                backend = backend.with_effort(effort);
            }
            Ok(FrontierBackend::Bedrock(backend))
        }
        FrontierProvider::Anthropic => {
            let api_key = frontier
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .ok_or_else(|| {
                    PortError::Failed("FrontierConfig api_key is required for Anthropic".to_owned())
                })?;
            let mut backend = AnthropicBackend::new(model, api_key);
            if let Some(base_url) = frontier.base_url.as_deref() {
                backend = backend.with_base_url(base_url);
            }
            if let Some(effort) = frontier.effort {
                backend = backend.with_effort(effort);
            }
            Ok(FrontierBackend::Anthropic(backend))
        }
        FrontierProvider::OpenRouter => {
            let base_url = frontier.base_url.as_deref().unwrap_or(OPENROUTER_BASE_URL);
            let mut backend = OpenRouterBackend::new(model, base_url);
            if let Some(api_key) = frontier
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|key| !key.is_empty())
            {
                backend = backend.with_api_key(api_key.to_owned());
            }
            if let Some(effort) = frontier.effort {
                backend = backend.with_effort(effort);
            }
            Ok(FrontierBackend::OpenRouter(backend))
        }
        FrontierProvider::Ollama => {
            let base_url = frontier.base_url.as_deref().unwrap_or(local_base_url);
            // Omit with_num_ctx on frontier Ollama so cloud/large models keep their own window.
            let mut backend =
                OllamaBackend::new(model, base_url).with_keep_alive(keep_alive.clone());
            if let Some(api_key) = frontier
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|key| !key.is_empty())
            {
                backend = backend.with_api_key(api_key.to_owned());
            }
            Ok(FrontierBackend::Ollama(backend))
        }
    }
}

fn build_frontier_system_prompt(effective_system_prompt: &str) -> String {
    if effective_system_prompt.trim().is_empty() {
        FRONTIER_AFTER_VAMP_INSTRUCTION.to_owned()
    } else {
        format!("{effective_system_prompt}\n\n{FRONTIER_AFTER_VAMP_INSTRUCTION}")
    }
}

fn build_vamp_coordinator(
    base_url: &str,
    model: &str,
    keep_alive: &str,
    effective_num_ctx: u32,
    connect_timeout: Duration,
    vamp_config: VampConfig,
    output_language: Option<Language>,
) -> Result<VampCoordinator, PortError> {
    let generator = OllamaVampGenerator::new(OllamaVampConfig {
        base_url: base_url.to_owned(),
        model: model.to_owned(),
        keep_alive: keep_alive.to_owned(),
        num_ctx: Some(effective_num_ctx),
        connect_timeout,
    })?
    .with_output_language(output_language);
    VampCoordinator::new(Arc::new(generator), vamp_config)
}

fn load_workspace_summary(
    workspace_root: Option<&Path>,
    secrets: &[String],
    warnings: &mut Vec<String>,
) -> Option<String> {
    let root = workspace_root?;
    let path = root.join("AGENTS.md");
    match std::fs::read_to_string(&path) {
        Ok(content) => {
            let trimmed = content.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(
                    trimmed
                        .chars()
                        .take(MAX_WORKSPACE_SUMMARY_CHARS)
                        .collect::<String>(),
                )
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            let warning = format!(
                "failed to read workspace AGENTS.md summary from `{}`: {err}",
                path.display()
            );
            warnings.push(redact_text(&warning, secrets));
            None
        }
    }
}

fn redact_mcp_reports(reports: &mut [McpConnectReport], secrets: &[String]) {
    for report in reports {
        if let McpConnectReport::Failed { error, .. } = report {
            *error = redact_text(error, secrets);
        }
    }
}

/// Embedded Talos harness [`LlmClient`] backed by upstream
/// `harness::ollama::OllamaBackend` native `turn_stream`, persistent `SqliteRunStore`
/// state, fail-open Streamable HTTP MCP tools, optional allowlisted Python `run_script`
/// execution, optional multi-provider frontier escalation with parallel local vamps,
/// barge-in reconciliation, and Tier-3 prose compaction.
pub struct TalosLlmClient {
    config: TalosConfig,
    base_url: String,
    keep_alive: KeepAlive,
    effective_system_prompt: String,
    frontier_system_prompt: String,
    output_language: Option<Language>,
    effective_num_ctx: u32,
    primary_backend: PrimaryBackend,
    frontier_backend: Option<FrontierBackend>,
    router: Option<ConfidenceGatedRouter<OllamaBinaryClassifier>>,
    workspace_summary: Option<String>,
    vamp_coordinator: Option<VampCoordinator>,
    escalation_telemetry_tx: Option<mpsc::Sender<EscalationTurnTelemetry>>,
    last_escalation_telemetry: Option<EscalationTurnTelemetry>,
    redaction_secrets: Vec<String>,
    runtime: Runtime,
    http_client: Client,
    store: Arc<SqliteRunStore>,
    tools: ToolRegistry,
    local_tool_names: Arc<BTreeSet<String>>,
    tool_ctx: ToolCtx,
    script_dir: Option<PathBuf>,
    mcp_reports: Vec<McpConnectReport>,
    cancel_tx: watch::Sender<bool>,
    last_raw_prompt_tokens: Option<u64>,
    compaction_warnings: Vec<String>,
}

impl fmt::Debug for TalosLlmClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TalosLlmClient")
            .field("config", &self.config)
            .field("base_url", &self.base_url)
            .field("keep_alive", &self.keep_alive)
            .field("effective_num_ctx", &self.effective_num_ctx)
            .field("frontier_enabled", &self.frontier_backend.is_some())
            .field("router_enabled", &self.router.is_some())
            .field(
                "workspace_summary_attached",
                &self.workspace_summary.is_some(),
            )
            .field("script_dir", &self.script_dir)
            .field("mcp_reports", &self.mcp_reports)
            .field("last_raw_prompt_tokens", &self.last_raw_prompt_tokens)
            .field("compaction_warnings", &self.compaction_warnings)
            .field("last_escalation_telemetry", &self.last_escalation_telemetry)
            .finish_non_exhaustive()
    }
}

fn build_auto_router(
    config: &TalosConfig,
    redaction_secrets: &[String],
    compaction_warnings: &mut Vec<String>,
) -> Result<
    (
        Option<ConfidenceGatedRouter<OllamaBinaryClassifier>>,
        Option<String>,
    ),
    PortError,
> {
    if config.frontier_mode() != FrontierMode::Auto {
        return Ok((None, None));
    }
    let classifier = OllamaBinaryClassifier::new(config.frontier.ollama_router.clone())
        .map_err(|err| redact_port_error(err, redaction_secrets))?;
    let router = ConfidenceGatedRouter::new(classifier, config.frontier.router.clone())
        .map_err(|err| redact_port_error(err, redaction_secrets))?;
    let summary = load_workspace_summary(
        config.workspace_root.as_deref(),
        redaction_secrets,
        compaction_warnings,
    );
    Ok((Some(router), summary))
}

enum PrimaryBackend {
    Ollama(OllamaBackend),
    Anthropic(AnthropicBackend),
}

impl PrimaryBackend {
    fn new(
        config: &TalosConfig,
        base_url: &str,
        effective_num_ctx: u32,
        keep_alive: KeepAlive,
    ) -> Self {
        match &config.provider {
            TalosProvider::Ollama => Self::Ollama(build_ollama_backend(
                &config.model,
                base_url,
                effective_num_ctx,
                config.think,
                keep_alive,
            )),
            TalosProvider::Anthropic(provider) => Self::Anthropic(
                AnthropicBackend::new(&provider.model, &provider.api_key)
                    .with_effort(provider.effort),
            ),
        }
    }

    async fn run_turn(
        &self,
        tools: &ToolRegistry,
        ctx: &ToolCtx,
        config: &RunConfig,
        persistence: &Persistence,
    ) -> Result<RunResult, StoreError> {
        match self {
            Self::Ollama(backend) => run_turn(backend, tools, ctx, config, persistence).await,
            Self::Anthropic(backend) => run_turn(backend, tools, ctx, config, persistence).await,
        }
    }
}

fn build_ollama_backend(
    model: &str,
    base_url: &str,
    effective_num_ctx: u32,
    think: ThinkLevel,
    keep_alive: KeepAlive,
) -> OllamaBackend {
    OllamaBackend::new(model, base_url)
        .with_num_ctx(effective_num_ctx)
        .with_think(think)
        .with_keep_alive(keep_alive)
}

impl TalosLlmClient {
    /// Validates `config`, initializes an isolated `tokio` `current_thread` runtime,
    /// opens `SqliteRunStore`, constructs optional frontier backend/router/vamp coordinator,
    /// registers local workspace / `run_script` tools, and connects configured MCP servers fail-open.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if [`TalosConfig::validate`] fails, if the `tokio`
    /// runtime or HTTP client cannot be built, or if `SqliteRunStore`, `RunScriptTool`,
    /// the frontier backend, router, vamp coordinator, or `ToolCtx` fails to initialize.
    pub fn new(config: TalosConfig) -> Result<Self, PortError> {
        let redaction_secrets = collect_redaction_secrets(&config);
        config
            .validate()
            .map_err(|err| redact_port_error(err, &redaction_secrets))?;
        let base_url = config.base_url.trim().trim_end_matches('/').to_owned();
        let keep_alive = KeepAlive::from_str(if matches!(config.provider, TalosProvider::Ollama) {
            &config.keep_alive
        } else {
            DEFAULT_KEEP_ALIVE
        })
        .map_err(|err| {
            redact_port_error(
                PortError::Failed(format!("TalosConfig keep_alive is invalid: {err}")),
                &redaction_secrets,
            )
        })?;
        let effective_system_prompt = config.effective_system_prompt();
        let frontier_system_prompt = build_frontier_system_prompt(&effective_system_prompt);
        let effective_num_ctx = config.num_ctx.unwrap_or(DEFAULT_TALOS_NUM_CTX);
        let primary_backend =
            PrimaryBackend::new(&config, &base_url, effective_num_ctx, keep_alive.clone());

        let mut compaction_warnings = Vec::new();
        let (frontier_backend, vamp_coordinator) = if config.frontier_mode() == FrontierMode::Off {
            (None, None)
        } else {
            let backend = build_frontier_backend(&config.frontier, &base_url, &keep_alive)
                .map_err(|err| redact_port_error(err, &redaction_secrets))?;
            let coordinator = build_vamp_coordinator(
                &base_url,
                &config.model,
                &config.keep_alive,
                effective_num_ctx,
                config.connect_timeout,
                config.frontier.vamp,
                None,
            )
            .map_err(|err| redact_port_error(err, &redaction_secrets))?;
            (Some(backend), Some(coordinator))
        };

        let (router, workspace_summary) =
            build_auto_router(&config, &redaction_secrets, &mut compaction_warnings)?;

        let runtime = RuntimeBuilder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| PortError::Failed(format!("failed to build tokio runtime: {err}")))?;

        let http_client = Client::builder()
            .no_proxy()
            .connect_timeout(config.connect_timeout)
            .read_timeout(config.read_timeout)
            .build()
            .map_err(|err| PortError::Failed(format!("failed to build HTTP client: {err}")))?;

        let store = match &config.store_path {
            Some(path) => SqliteRunStore::open(path),
            None => SqliteRunStore::open_in_memory(),
        }
        .map_err(|err| PortError::Failed(format!("failed to open SqliteRunStore: {err}")))?;

        let tool_ctx = build_tool_ctx(config.workspace_root.as_deref())
            .map_err(|err| redact_port_error(err, &redaction_secrets))?;
        let (cancel_tx, _) = watch::channel(false);
        let AssembledTools {
            tools,
            local_tool_names,
            script_dir,
            mut mcp_reports,
        } = assemble_tool_registry(&runtime, &config, &cancel_tx)
            .map_err(|err| redact_port_error(err, &redaction_secrets))?;
        redact_mcp_reports(&mut mcp_reports, &redaction_secrets);

        Ok(Self {
            config,
            base_url,
            keep_alive,
            effective_system_prompt,
            frontier_system_prompt,
            output_language: None,
            effective_num_ctx,
            primary_backend,
            frontier_backend,
            router,
            workspace_summary,
            vamp_coordinator,
            escalation_telemetry_tx: None,
            last_escalation_telemetry: None,
            redaction_secrets,
            runtime,
            http_client,
            store: Arc::new(store),
            tools,
            local_tool_names: Arc::new(local_tool_names),
            tool_ctx,
            script_dir,
            mcp_reports,
            cancel_tx,
            last_raw_prompt_tokens: None,
            compaction_warnings,
        })
    }

    /// Attaches a non-blocking push channel receiving [`EscalationTurnTelemetry`] on every
    /// exit path of [`LlmClient::stream_response`].
    #[must_use]
    pub fn with_escalation_telemetry_sender(
        mut self,
        tx: mpsc::Sender<EscalationTurnTelemetry>,
    ) -> Self {
        self.escalation_telemetry_tx = Some(tx);
        self
    }

    /// Returns the [`EscalationTurnTelemetry`] recorded for the most recent turn, if any.
    #[must_use]
    pub const fn last_escalation_telemetry(&self) -> Option<&EscalationTurnTelemetry> {
        self.last_escalation_telemetry.as_ref()
    }

    /// Makes the local, frontier and vamp system prompts ask for every reply in `language`.
    /// `None` changes nothing.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if the vamp coordinator cannot be rebuilt.
    pub(crate) fn with_output_language(
        mut self,
        language: Option<Language>,
    ) -> Result<Self, PortError> {
        self.output_language = language;
        self.effective_system_prompt =
            with_reply_language(self.config.effective_system_prompt(), language);
        self.frontier_system_prompt = build_frontier_system_prompt(&self.effective_system_prompt);
        if self.config.frontier_mode() != FrontierMode::Off {
            self.vamp_coordinator = Some(
                build_vamp_coordinator(
                    &self.base_url,
                    &self.config.model,
                    &self.config.keep_alive,
                    self.effective_num_ctx,
                    self.config.connect_timeout,
                    self.config.frontier.vamp,
                    language,
                )
                .map_err(|err| redact_port_error(err, &self.redaction_secrets))?,
            );
        }
        Ok(self)
    }

    #[cfg(test)]
    pub(super) fn with_anthropic_base_url(mut self, url: String) -> Self {
        let TalosProvider::Anthropic(provider) = &self.config.provider else {
            panic!("test must select Anthropic");
        };
        self.primary_backend = PrimaryBackend::Anthropic(
            AnthropicBackend::new(&provider.model, &provider.api_key)
                .with_effort(provider.effort)
                .with_base_url(url),
        );
        self
    }

    #[cfg(test)]
    fn with_bedrock_test_endpoint(mut self, endpoint_url: &str, region: &str) -> Self {
        if let Some(FrontierBackend::Bedrock(backend)) = self.frontier_backend.take() {
            self.frontier_backend = Some(FrontierBackend::Bedrock(
                backend.with_test_endpoint(endpoint_url, region),
            ));
        }
        self
    }

    /// Returns the client's validated [`TalosConfig`].
    #[must_use]
    pub const fn config(&self) -> &TalosConfig {
        &self.config
    }

    /// Returns the effective `options.num_ctx` pinned on requests.
    #[must_use]
    pub const fn effective_num_ctx(&self) -> u32 {
        self.effective_num_ctx
    }

    /// Returns the canonicalized allowlisted script directory when `run_script` is enabled.
    #[must_use]
    pub fn script_dir(&self) -> Option<&Path> {
        self.script_dir.as_deref()
    }

    /// Returns the per-server MCP connection reports captured at initialization.
    #[must_use]
    pub fn mcp_reports(&self) -> &[McpConnectReport] {
        &self.mcp_reports
    }

    /// Returns diagnostic warnings recorded during fail-open proactive compactions
    /// and post-cancel store reconciliation.
    #[must_use]
    pub fn compaction_warnings(&self) -> &[String] {
        &self.compaction_warnings
    }

    /// Probes `POST /api/show` when [`TalosConfig::num_ctx`] is `None` to clamp
    /// [`DEFAULT_TALOS_NUM_CTX`] down to the advertised model context length (falling back
    /// to [`DEFAULT_TALOS_NUM_CTX`] on probe failure), rebuilds the retained
    /// [`OllamaBackend`] and local [`VampCoordinator`] if `effective_num_ctx` changed, and
    /// sends a non-streaming `POST /api/chat` warm-up request.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Unavailable`] on transport/timeout failure or [`PortError::Failed`]
    /// if Ollama returns a non-success HTTP status, malformed JSON, or an error payload.
    pub fn warm_up(&mut self) -> Result<(), PortError> {
        if let PrimaryBackend::Anthropic(backend) = &self.primary_backend {
            let request = TurnRequest {
                system: Some(&self.effective_system_prompt),
                messages: &[Message::User {
                    content: vec![UserBlock::Text("Hello".to_owned())],
                }],
                tools: &self.tools.list(),
                params: &anthropic_params(32),
            };
            return self
                .runtime
                .block_on(backend.turn(&request))
                .map(|_| ())
                .map_err(|error| anthropic_startup_error(&error));
        }
        let prev_num_ctx = self.effective_num_ctx;
        if let Some(explicit) = self.config.num_ctx {
            self.effective_num_ctx = explicit;
        } else {
            self.effective_num_ctx = match self.runtime.block_on(resolve_context_length(
                &self.base_url,
                &self.config.model,
                None,
            )) {
                Ok(resolved) => DEFAULT_TALOS_NUM_CTX.min(resolved.value),
                Err(_) => DEFAULT_TALOS_NUM_CTX,
            };
        }
        if self.effective_num_ctx != prev_num_ctx {
            self.primary_backend = PrimaryBackend::Ollama(build_ollama_backend(
                &self.config.model,
                &self.base_url,
                self.effective_num_ctx,
                self.config.think,
                self.keep_alive.clone(),
            ));
            if self.config.frontier_mode() != FrontierMode::Off {
                self.vamp_coordinator = Some(
                    build_vamp_coordinator(
                        &self.base_url,
                        &self.config.model,
                        &self.config.keep_alive,
                        self.effective_num_ctx,
                        self.config.connect_timeout,
                        self.config.frontier.vamp,
                        self.output_language,
                    )
                    .map_err(|err| redact_port_error(err, &self.redaction_secrets))?,
                );
            }
        }

        let request = WarmupChatRequest {
            model: &self.config.model,
            messages: Vec::new(),
            stream: false,
            think: false,
            keep_alive: &self.keep_alive,
            options: WarmupOptions {
                num_ctx: self.effective_num_ctx,
            },
        };
        let chat_url = format!("{}/api/chat", self.base_url);
        let http_client = self.http_client.clone();

        self.runtime
            .block_on(async move {
                let mut response = http_client
                    .post(&chat_url)
                    .json(&request)
                    .send()
                    .await
                    .map_err(|err| map_reqwest_port_error(&err))?;

                let status = response.status();
                if !status.is_success() {
                    let detail = read_limited_error_text(&mut response, MAX_ERROR_BODY_BYTES).await;
                    return Err(PortError::Failed(format!(
                        "Ollama warm_up returned HTTP {}: {detail}",
                        status.as_u16()
                    )));
                }

                let body_bytes = read_limited_body_bytes(&mut response, MAX_RESPONSE_BODY_BYTES)
                    .await
                    .map_err(|err| {
                        PortError::Failed(format!("Ollama warm_up body read failed: {err}"))
                    })?;

                let parsed: OllamaChatResponse =
                    serde_json::from_slice(&body_bytes).map_err(|err| {
                        PortError::Failed(format!("Ollama warm_up returned invalid JSON: {err}"))
                    })?;
                if let Some(error_msg) = parsed.error {
                    return Err(PortError::Failed(format!(
                        "Ollama warm_up returned error: {error_msg}"
                    )));
                }
                Ok(())
            })
            .map_err(|err| redact_port_error(err, &self.redaction_secrets))
    }
}

impl LlmClient for TalosLlmClient {
    fn stream_response(
        &mut self,
        turn_id: TurnId,
        messages: &[ChatMessage],
        cancel: &dyn CancelCheck,
        on_event: &mut dyn FnMut(ResponderEvent),
    ) -> Result<(), PortError> {
        let mut telemetry = EscalationTurnTelemetry::new(turn_id, self.config.frontier_mode());

        if cancel.is_cancelled(turn_id) {
            telemetry.outcome = EscalationTurnOutcome::Cancelled;
            self.finalize_telemetry(telemetry);
            return Err(PortError::Cancelled);
        }

        let (user_prompt, preceding_turns) = match split_latest_user_prompt(messages) {
            Ok(pair) => pair,
            Err(err) => {
                let redacted = redact_port_error(err, &self.redaction_secrets);
                telemetry.outcome = EscalationTurnOutcome::Failed;
                telemetry.error = Some(redacted.to_string());
                self.finalize_telemetry(telemetry);
                return Err(redacted);
            }
        };

        let trigger_mode = match self.config.frontier_mode() {
            FrontierMode::Off => {
                return self.execute_local_and_finalize(
                    turn_id,
                    &user_prompt,
                    cancel,
                    on_event,
                    telemetry,
                );
            }
            FrontierMode::Always => VampTriggerMode::LatencyGated,
            FrontierMode::Auto => {
                let recent_turns_count = preceding_turns
                    .len()
                    .min(self.config.frontier.router.max_recent_turns);
                telemetry.router_recent_turns_count = Some(recent_turns_count);
                telemetry.router_workspace_summary_attached = self.workspace_summary.is_some();

                let mut routing_input =
                    RoutingInput::new(user_prompt.clone()).with_recent_turns(preceding_turns);
                if let Some(summary) = &self.workspace_summary {
                    routing_input = routing_input.with_workspace_summary(summary.clone());
                }

                let route_outcome = self.route_turn_with_cancel(turn_id, &routing_input, cancel);
                let cancelled =
                    route_outcome.source == RouteSource::Cancelled || cancel.is_cancelled(turn_id);
                let decision = route_outcome.decision;
                telemetry.route = Some(route_outcome);

                if cancelled {
                    telemetry.outcome = EscalationTurnOutcome::Cancelled;
                    self.finalize_telemetry(telemetry);
                    return Err(PortError::Cancelled);
                }

                match decision {
                    RouteDecision::Local => {
                        return self.execute_local_and_finalize(
                            turn_id,
                            &user_prompt,
                            cancel,
                            on_event,
                            telemetry,
                        );
                    }
                    RouteDecision::Frontier => VampTriggerMode::ImmediateRace,
                }
            }
        };

        self.execute_frontier_and_finalize(
            turn_id,
            &user_prompt,
            trigger_mode,
            cancel,
            on_event,
            telemetry,
        )
    }
}

enum FrontierExecutionOutcome {
    Completed,
    Cancelled,
    LoopError {
        error: PortError,
        fallback_eligible: bool,
    },
    Failed(PortError),
    WorkerPanicked,
}

impl TalosLlmClient {
    fn finalize_telemetry(&mut self, mut telemetry: EscalationTurnTelemetry) {
        telemetry.redact(&self.redaction_secrets);
        if let Some(tx) = &self.escalation_telemetry_tx {
            // Non-blocking push; ignore SendError when the receiver has been dropped.
            drop(tx.send(telemetry.clone()));
        }
        self.last_escalation_telemetry = Some(telemetry);
    }

    fn route_turn_with_cancel(
        &self,
        turn_id: TurnId,
        input: &RoutingInput,
        cancel: &dyn CancelCheck,
    ) -> RoutingOutcome {
        let Some(router) = self.router.as_ref() else {
            return RoutingOutcome {
                decision: RouteDecision::Frontier,
                source: RouteSource::FailOpenError,
                confidence: None,
                detail: Some("Auto escalation router is not initialized".to_owned()),
            };
        };

        let _: bool = self.cancel_tx.send_replace(false);
        let cancel_signal = CancelSignal::new();
        let route_cancel_rx = self.cancel_tx.subscribe();
        let (done_tx, done_rx) = mpsc::channel();
        let runtime = &self.runtime;
        let cancel_tx = &self.cancel_tx;

        thread::scope(|scope| {
            let worker = scope.spawn(move || {
                let outcome = runtime.block_on(router.route(input, route_cancel_rx));
                let _sent: Result<(), mpsc::SendError<()>> = done_tx.send(());
                outcome
            });

            loop {
                if cancel.is_cancelled(turn_id) {
                    trigger_cancel(&cancel_signal, cancel_tx);
                    break;
                }
                match done_rx.recv_timeout(CANCEL_POLL_SLICE) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }

            worker.join().unwrap_or(RoutingOutcome {
                decision: RouteDecision::Frontier,
                source: RouteSource::FailOpenError,
                confidence: None,
                detail: Some("escalation router worker thread panicked".to_owned()),
            })
        })
    }

    fn execute_local_and_finalize(
        &mut self,
        turn_id: TurnId,
        user_prompt: &str,
        cancel: &dyn CancelCheck,
        on_event: &mut dyn FnMut(ResponderEvent),
        mut telemetry: EscalationTurnTelemetry,
    ) -> Result<(), PortError> {
        telemetry.executed_tier = Some(ExecutedTier::Local);
        telemetry.executed_model = Some(self.config.model.clone());

        let result = self.execute_local_turn(turn_id, user_prompt, cancel, on_event);
        let final_result = match result {
            Ok(()) => {
                telemetry.outcome = EscalationTurnOutcome::Completed;
                Ok(())
            }
            Err(PortError::Cancelled) => {
                telemetry.outcome = EscalationTurnOutcome::Cancelled;
                Err(PortError::Cancelled)
            }
            Err(err) => {
                let redacted = redact_port_error(err, &self.redaction_secrets);
                telemetry.outcome = EscalationTurnOutcome::Failed;
                telemetry.error = Some(redacted.to_string());
                Err(redacted)
            }
        };
        self.finalize_telemetry(telemetry);
        final_result
    }

    fn execute_local_turn(
        &mut self,
        turn_id: TurnId,
        user_prompt: &str,
        cancel: &dyn CancelCheck,
        on_event: &mut dyn FnMut(ResponderEvent),
    ) -> Result<(), PortError> {
        let _: bool = self.cancel_tx.send_replace(false);
        let cancel_signal = CancelSignal::new();

        let (bridge_tx, bridge_rx) = mpsc::channel();
        let delivered = Arc::new(Mutex::new(DeliveredTracker::default()));
        let last_raw_prompt = Arc::new(AtomicU64::new(self.last_raw_prompt_tokens.unwrap_or(0)));
        let saw_tool_call = Arc::new(AtomicBool::new(false));
        let tool_phase_iter = Arc::new(AtomicU32::new(0));
        let pre_turn_snapshot = Mutex::new(PreTurnSnapshotState::Unavailable);
        let sink = Arc::new(VoiceEventSink {
            bridge_tx,
            cancel_signal: cancel_signal.clone(),
            last_segment_done_iter: AtomicU32::new(0),
            tool_phase_iter: Arc::clone(&tool_phase_iter),
            last_raw_prompt_tokens: Arc::clone(&last_raw_prompt),
            saw_tool_call: Arc::clone(&saw_tool_call),
        });

        let chat_url = format!("{}/api/chat", self.base_url);
        let run_config =
            self.build_turn_run_config(user_prompt.to_owned(), sink, cancel_signal.clone());
        let persistence = self.build_turn_persistence();
        let compactor_ctx = self.build_compaction_context(&chat_url, &last_raw_prompt);

        let initial_raw_prompt_tokens = self.last_raw_prompt_tokens;
        let runtime = &self.runtime;
        let backend = &self.primary_backend;
        let tools = &self.tools;
        let tool_ctx = &self.tool_ctx;
        let cancel_tx = &self.cancel_tx;
        let delivered_ref = &delivered;
        let snapshot_ref = &pre_turn_snapshot;

        let (worker_outcome, poll_summary) = thread::scope(|scope| {
            let worker = scope.spawn(move || {
                runtime.block_on(execute_turn_with_compaction(
                    backend,
                    tools,
                    tool_ctx,
                    &run_config,
                    &persistence,
                    &compactor_ctx,
                    initial_raw_prompt_tokens,
                    &saw_tool_call,
                    delivered_ref,
                    snapshot_ref,
                    user_prompt,
                ))
            });

            let summary = run_bridge_poll_loop(
                &bridge_rx,
                turn_id,
                cancel,
                &cancel_signal,
                cancel_tx,
                &delivered,
                on_event,
            );
            drop(bridge_rx);

            let outcome = match worker.join() {
                Ok(outcome) => outcome,
                Err(_) => WorkerOutcome::WorkerPanicked,
            };
            (outcome, summary)
        });

        self.compaction_warnings.extend(
            worker_outcome
                .warnings()
                .iter()
                .map(|warning| redact_text(warning, &self.redaction_secrets)),
        );

        let is_cancelled_outcome = is_cancelled_worker_outcome(&worker_outcome);
        if poll_summary.cancelled || cancel.is_cancelled(turn_id) || is_cancelled_outcome {
            self.reconcile_after_cancel(
                user_prompt,
                &pre_turn_snapshot,
                &delivered,
                tool_phase_iter.load(Ordering::SeqCst),
            );
            return Err(PortError::Cancelled);
        }

        let observed_raw = last_raw_prompt.load(Ordering::SeqCst);
        self.last_raw_prompt_tokens = if observed_raw == 0 {
            None
        } else {
            Some(observed_raw)
        };

        finish_worker_outcome(
            self.config.provider_name(),
            worker_outcome,
            poll_summary.delivered_any_text,
            on_event,
        )
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Coordinates concurrent frontier and vamp workers, barge-in reconciliation, fail-open fallback rollback, and telemetry finalization in one sequential lifecycle"
    )]
    fn execute_frontier_and_finalize(
        &mut self,
        turn_id: TurnId,
        user_prompt: &str,
        trigger_mode: VampTriggerMode,
        cancel: &dyn CancelCheck,
        on_event: &mut dyn FnMut(ResponderEvent),
        mut telemetry: EscalationTurnTelemetry,
    ) -> Result<(), PortError> {
        // Reset local raw prompt occupancy whenever a turn executes on the frontier path.
        self.last_raw_prompt_tokens = None;

        let provider = self.config.frontier.provider;
        let frontier_model = self.config.frontier.model.trim().to_owned();
        telemetry.frontier_provider = Some(provider);
        telemetry.executed_tier = Some(ExecutedTier::Frontier);
        telemetry.executed_model = Some(frontier_model.clone());

        let (Some(frontier_backend), Some(vamp_coordinator)) = (
            self.frontier_backend.as_ref(),
            self.vamp_coordinator.as_ref(),
        ) else {
            let err = PortError::Failed(
                "frontier backend or vamp coordinator is not initialized".to_owned(),
            );
            telemetry.outcome = EscalationTurnOutcome::Failed;
            telemetry.error = Some(err.to_string());
            self.finalize_telemetry(telemetry);
            return Err(err);
        };

        let _: bool = self.cancel_tx.send_replace(false);
        let cancel_signal = CancelSignal::new();
        let (bridge_tx, bridge_rx) = mpsc::channel();
        let (frontier_tx, frontier_rx) = tokio_mpsc::unbounded_channel();
        let delivered = Arc::new(Mutex::new(DeliveredTracker::default()));
        let saw_tool_call = Arc::new(AtomicBool::new(false));
        let emitted_any_text = Arc::new(AtomicBool::new(false));
        let emitted_substantive_text = Arc::new(AtomicBool::new(false));
        let tool_phase_iter = Arc::new(AtomicU32::new(0));
        let frontier_delta_iters = Arc::new(Mutex::new(VecDeque::new()));
        let pre_turn_snapshot = Mutex::new(PreTurnSnapshotState::Unavailable);

        let sink = Arc::new(FrontierVoiceEventSink {
            frontier_tx: frontier_tx.clone(),
            cancel_signal: cancel_signal.clone(),
            frontier_delta_iters: Arc::clone(&frontier_delta_iters),
            emitted_any_text: Arc::clone(&emitted_any_text),
            emitted_substantive_text: Arc::clone(&emitted_substantive_text),
            local_tool_names: Arc::clone(&self.local_tool_names),
            saw_tool_call: Arc::clone(&saw_tool_call),
            tool_phase_iter: Arc::clone(&tool_phase_iter),
        });
        let frontier_run_config =
            self.build_frontier_run_config(user_prompt.to_owned(), sink, cancel_signal.clone());
        let frontier_persistence = self.build_frontier_persistence(provider, &frontier_model);
        let vamp_cancel_rx = self.cancel_tx.subscribe();
        let provider_label = provider.error_label();

        let runtime = &self.runtime;
        let store = &self.store;
        let session_id = self.config.session_id.as_str();
        let tools = &self.tools;
        let tool_ctx = &self.tool_ctx;
        let cancel_tx = &self.cancel_tx;
        let delivered_ref = &delivered;
        let snapshot_ref = &pre_turn_snapshot;
        let emitted_ref = &emitted_any_text;
        let delta_iters_ref = &frontier_delta_iters;

        let ((frontier_outcome, vamp_result), poll_summary) = thread::scope(|scope| {
            let frontier_cancel_signal = cancel_signal.clone();
            let worker = scope.spawn(move || {
                let frontier_fut = async move {
                    let snapshot = snapshot_pre_turn_store(store.as_ref(), session_id).await;
                    store_pre_turn_snapshot(snapshot_ref, snapshot.clone());
                    if let PreTurnSnapshotState::Failed(msg) = snapshot {
                        let err = PortError::Failed(msg);
                        drop(frontier_tx.send(FrontierEvent::Error(err.clone())));
                        drop(frontier_run_config);
                        drop(frontier_tx);
                        return FrontierExecutionOutcome::Failed(err);
                    }

                    let turn_res = run_frontier_turn(
                        frontier_backend,
                        tools,
                        tool_ctx,
                        &frontier_run_config,
                        &frontier_persistence,
                    )
                    .await;
                    drop(frontier_run_config);

                    let outcome = match turn_res {
                        Err(store_err) => {
                            let err = PortError::Failed(format!(
                                "Talos SqliteRunStore error: {store_err}"
                            ));
                            drop(frontier_tx.send(FrontierEvent::Error(err.clone())));
                            FrontierExecutionOutcome::Failed(err)
                        }
                        Ok(res) => {
                            if matches!(
                                res.outcome,
                                LoopOutcome::Cancelled { .. }
                                    | LoopOutcome::BackendError(BackendError::Cancelled { .. })
                            ) {
                                trigger_cancel(&frontier_cancel_signal, cancel_tx);
                                drop(frontier_tx.send(FrontierEvent::Error(PortError::Cancelled)));
                                FrontierExecutionOutcome::Cancelled
                            } else {
                                let saw_text = emitted_ref.load(Ordering::SeqCst);
                                if is_successful_loop_outcome(&res.outcome, saw_text) {
                                    drop(frontier_tx.send(FrontierEvent::TurnComplete));
                                    FrontierExecutionOutcome::Completed
                                } else {
                                    let fallback_eligible =
                                        is_transient_fallback_outcome(&res.outcome);
                                    let error = map_loop_outcome_error(
                                        provider_label,
                                        &res.outcome,
                                        saw_text,
                                    );
                                    drop(frontier_tx.send(FrontierEvent::Error(error.clone())));
                                    FrontierExecutionOutcome::LoopError {
                                        error,
                                        fallback_eligible,
                                    }
                                }
                            }
                        }
                    };
                    drop(frontier_tx);
                    outcome
                };

                let vamp_bridge_tx = bridge_tx.clone();
                let vamp_fut = vamp_coordinator.run_turn_classified(
                    user_prompt,
                    trigger_mode,
                    frontier_rx,
                    vamp_cancel_rx,
                    |event| {
                        let item = match event {
                            ClassifiedVampEvent::VampTextDelta(text) => {
                                BridgeItem::VampTextDelta(text)
                            }
                            ClassifiedVampEvent::FrontierTextDelta(text) => {
                                let iteration = delta_iters_ref
                                    .lock()
                                    .ok()
                                    .and_then(|mut queue| queue.pop_front())
                                    .unwrap_or(1);
                                BridgeItem::FrontierTextDelta { iteration, text }
                            }
                            ClassifiedVampEvent::ToolCall { .. } => return,
                            ClassifiedVampEvent::SegmentDone => BridgeItem::SegmentDone,
                            ClassifiedVampEvent::TurnComplete => BridgeItem::TurnComplete,
                        };
                        drop(vamp_bridge_tx.send(item));
                    },
                );

                let pair = runtime.block_on(async { tokio::join!(frontier_fut, vamp_fut) });
                drop(bridge_tx);
                pair
            });

            let summary = run_bridge_poll_loop(
                &bridge_rx,
                turn_id,
                cancel,
                &cancel_signal,
                cancel_tx,
                delivered_ref,
                on_event,
            );
            drop(bridge_rx);

            let joined = worker.join().unwrap_or_else(|_| {
                (
                    FrontierExecutionOutcome::WorkerPanicked,
                    Err(super::vamp::ClassifiedVampFailure {
                        error: PortError::Failed(
                            "Talos frontier worker thread panicked while executing turn".to_owned(),
                        ),
                        partial: VampTurnOutcome {
                            canonical_text: String::new(),
                            vamp_utterances: Vec::new(),
                            vamp_warnings: Vec::new(),
                            initial_vamp_suppressed: false,
                        },
                        vamp_segment_open: false,
                    }),
                )
            });
            (joined, summary)
        });

        let vamp_cancelled =
            matches!(&vamp_result, Err(failure) if failure.error == PortError::Cancelled);
        let vamp_non_cancel_err = match &vamp_result {
            Err(failure) if failure.error != PortError::Cancelled => Some(failure.error.clone()),
            Ok(_) | Err(_) => None,
        };
        let (vamp_outcome, vamp_segment_open) = match vamp_result {
            Ok(outcome) => (outcome, false),
            Err(failure) => (failure.partial, failure.vamp_segment_open),
        };
        telemetry.apply_vamp_outcome(vamp_outcome);

        let is_cancelled = poll_summary.cancelled
            || cancel.is_cancelled(turn_id)
            || vamp_cancelled
            || matches!(frontier_outcome, FrontierExecutionOutcome::Cancelled);
        if is_cancelled {
            self.reconcile_after_cancel(
                user_prompt,
                &pre_turn_snapshot,
                &delivered,
                tool_phase_iter.load(Ordering::SeqCst),
            );
            telemetry.outcome = EscalationTurnOutcome::Cancelled;
            self.finalize_telemetry(telemetry);
            return Err(PortError::Cancelled);
        }

        let frontier_emitted_substantive_text = emitted_substantive_text.load(Ordering::SeqCst)
            || poll_summary.delivered_substantive_text;
        let frontier_started_tool = saw_tool_call.load(Ordering::SeqCst);

        match frontier_outcome {
            FrontierExecutionOutcome::Completed => {
                if let Some(err) = vamp_non_cancel_err {
                    let redacted = redact_port_error(err, &self.redaction_secrets);
                    telemetry.outcome = EscalationTurnOutcome::Failed;
                    telemetry.error = Some(redacted.to_string());
                    self.finalize_telemetry(telemetry);
                    return Err(redacted);
                }
                // VampCoordinator is the sole emitter of ResponderEvent::TurnComplete
                // on coordinated frontier turns.
                telemetry.outcome = EscalationTurnOutcome::Completed;
                self.finalize_telemetry(telemetry);
                Ok(())
            }
            FrontierExecutionOutcome::LoopError {
                error,
                fallback_eligible,
                ..
            } if fallback_eligible
                && !frontier_emitted_substantive_text
                && !frontier_started_tool =>
            {
                let redacted_reason = redact_text(&error.to_string(), &self.redaction_secrets);
                if vamp_segment_open {
                    if cancel.is_cancelled(turn_id) {
                        self.reconcile_after_cancel(
                            user_prompt,
                            &pre_turn_snapshot,
                            &delivered,
                            tool_phase_iter.load(Ordering::SeqCst),
                        );
                        telemetry.outcome = EscalationTurnOutcome::Cancelled;
                        self.finalize_telemetry(telemetry);
                        return Err(PortError::Cancelled);
                    }
                    on_event(ResponderEvent::SegmentDone);
                    if cancel.is_cancelled(turn_id) {
                        self.reconcile_after_cancel(
                            user_prompt,
                            &pre_turn_snapshot,
                            &delivered,
                            tool_phase_iter.load(Ordering::SeqCst),
                        );
                        telemetry.outcome = EscalationTurnOutcome::Cancelled;
                        self.finalize_telemetry(telemetry);
                        return Err(PortError::Cancelled);
                    }
                }

                let snapshot_state = pre_turn_snapshot
                    .lock()
                    .map_or(PreTurnSnapshotState::Unavailable, |guard| guard.clone());
                if let Err(rb_err) = self.runtime.block_on(rollback_failed_frontier_turn(
                    self.store.as_ref(),
                    &self.config.session_id,
                    user_prompt,
                    &snapshot_state,
                )) {
                    let err = redact_port_error(
                        PortError::Failed(format!(
                            "frontier fallback aborted because SqliteRunStore rollback failed: {rb_err}"
                        )),
                        &self.redaction_secrets,
                    );
                    telemetry.outcome = EscalationTurnOutcome::Failed;
                    telemetry.error = Some(err.to_string());
                    self.finalize_telemetry(telemetry);
                    return Err(err);
                }

                telemetry.fell_back_to_local = true;
                telemetry.fallback_reason = Some(redacted_reason);

                if cancel.is_cancelled(turn_id) {
                    telemetry.outcome = EscalationTurnOutcome::Cancelled;
                    self.finalize_telemetry(telemetry);
                    return Err(PortError::Cancelled);
                }
                on_event(ResponderEvent::TextDelta(FRONTIER_FALLBACK_NOTE.to_owned()));
                if cancel.is_cancelled(turn_id) {
                    telemetry.outcome = EscalationTurnOutcome::Cancelled;
                    self.finalize_telemetry(telemetry);
                    return Err(PortError::Cancelled);
                }
                on_event(ResponderEvent::SegmentDone);
                if cancel.is_cancelled(turn_id) {
                    telemetry.outcome = EscalationTurnOutcome::Cancelled;
                    self.finalize_telemetry(telemetry);
                    return Err(PortError::Cancelled);
                }

                self.execute_local_and_finalize(turn_id, user_prompt, cancel, on_event, telemetry)
            }
            FrontierExecutionOutcome::LoopError { error, .. }
            | FrontierExecutionOutcome::Failed(error) => {
                let redacted = redact_port_error(error, &self.redaction_secrets);
                telemetry.outcome = EscalationTurnOutcome::Failed;
                telemetry.error = Some(redacted.to_string());
                self.finalize_telemetry(telemetry);
                Err(redacted)
            }
            FrontierExecutionOutcome::WorkerPanicked => {
                let err = PortError::Failed(
                    "Talos frontier worker thread panicked while executing turn".to_owned(),
                );
                telemetry.outcome = EscalationTurnOutcome::Failed;
                telemetry.error = Some(err.to_string());
                self.finalize_telemetry(telemetry);
                Err(err)
            }
            FrontierExecutionOutcome::Cancelled => {
                telemetry.outcome = EscalationTurnOutcome::Cancelled;
                self.finalize_telemetry(telemetry);
                Err(PortError::Cancelled)
            }
        }
    }
}

fn finish_worker_outcome(
    provider: &str,
    worker_outcome: WorkerOutcome,
    delivered_any_text: bool,
    on_event: &mut dyn FnMut(ResponderEvent),
) -> Result<(), PortError> {
    match worker_outcome {
        WorkerOutcome::Completed { result, .. } => {
            map_loop_outcome(provider, &result.outcome, delivered_any_text, on_event)
        }
        WorkerOutcome::Failed { error, .. } => Err(error),
        WorkerOutcome::WorkerPanicked => Err(PortError::Failed(
            "Talos worker thread panicked while executing turn".to_owned(),
        )),
    }
}

struct AssembledTools {
    tools: ToolRegistry,
    local_tool_names: BTreeSet<String>,
    script_dir: Option<PathBuf>,
    mcp_reports: Vec<McpConnectReport>,
}

fn assemble_tool_registry(
    runtime: &Runtime,
    config: &TalosConfig,
    cancel_tx: &watch::Sender<bool>,
) -> Result<AssembledTools, PortError> {
    let mut raw_registry = ToolRegistry::new();
    let mut registered_local_names = BTreeSet::new();
    let local_tool_names: &[&str] = if config.workspace_root.is_some() {
        raw_registry.register(READ_FILE_TOOL_NAME, Arc::new(NumberedReadFileTool));
        raw_registry.register("list_files", Arc::new(ListFilesTool));
        raw_registry.register(SEARCH_FILES_TOOL_NAME, Arc::new(SearchFilesTool));
        &[READ_FILE_TOOL_NAME, "list_files", SEARCH_FILES_TOOL_NAME]
    } else {
        &[]
    };

    let script_dir = if let Some(dir) = &config.allow_script_dir {
        let script_tool = RunScriptTool::new(RunScriptConfig::new(dir), cancel_tx.subscribe())?;
        let canonical_dir = script_tool.script_dir().to_path_buf();
        raw_registry.register(RUN_SCRIPT_TOOL_NAME, Arc::new(script_tool));
        Some(canonical_dir)
    } else {
        None
    };

    let mcp_reports = if config.mcp_servers.is_empty() {
        Vec::new()
    } else {
        runtime.block_on(connect_and_register(
            &mut raw_registry,
            &config.mcp_servers,
            config.mcp_connect_timeout,
        ))
    };

    let mut tools = ToolRegistry::new();
    for &name in local_tool_names {
        if let Some(inner) = raw_registry.remove(name) {
            let _inserted: bool = registered_local_names.insert(name.to_owned());
            tools.register(
                name,
                Arc::new(CancellableTool {
                    inner,
                    cancel_rx: cancel_tx.subscribe(),
                }),
            );
        }
    }
    // Register RunScriptTool directly (never wrapped in CancellableTool) so its own
    // cancel_rx listener runs ProcessGroupGuard::kill_group_and_reap and drains pipes.
    if script_dir.is_some()
        && let Some(script_tool) = raw_registry.remove(RUN_SCRIPT_TOOL_NAME)
    {
        let _inserted: bool = registered_local_names.insert(RUN_SCRIPT_TOOL_NAME.to_owned());
        tools.register(RUN_SCRIPT_TOOL_NAME, script_tool);
    }
    for report in &mcp_reports {
        if let McpConnectReport::Connected {
            tools: tool_names, ..
        } = report
        {
            for name in tool_names {
                if let Some(inner) = raw_registry.remove(name) {
                    tools.register(
                        name.clone(),
                        Arc::new(CancellableTool {
                            inner,
                            cancel_rx: cancel_tx.subscribe(),
                        }),
                    );
                }
            }
        }
    }
    Ok(AssembledTools {
        tools,
        local_tool_names: registered_local_names,
        script_dir,
        mcp_reports,
    })
}

fn is_cancelled_worker_outcome(worker_outcome: &WorkerOutcome) -> bool {
    matches!(
        worker_outcome,
        WorkerOutcome::Completed { result, .. }
            if matches!(
                result.outcome,
                LoopOutcome::Cancelled { .. }
                    | LoopOutcome::BackendError(BackendError::Cancelled { .. })
            )
    )
}

impl TalosLlmClient {
    fn build_compaction_context<'a>(
        &'a self,
        chat_url: &'a str,
        last_raw_prompt_tokens: &'a AtomicU64,
    ) -> CompactionContext<'a> {
        CompactionContext {
            primary_backend: &self.primary_backend,
            http_client: &self.http_client,
            chat_url,
            model: &self.config.model,
            keep_alive: &self.keep_alive,
            effective_num_ctx: self.effective_num_ctx,
            system_prompt: &self.effective_system_prompt,
            tool_schemas: self.tools.list(),
            session_id: &self.config.session_id,
            compact_threshold_pct: self.config.compact_threshold_pct,
            proactive: matches!(self.config.provider, TalosProvider::Ollama)
                || self.config.num_ctx.is_some(),
            keep_recent: self.config.compact_keep_recent_messages,
            store: &self.store,
            cancel_rx: self.cancel_tx.subscribe(),
            last_raw_prompt_tokens,
        }
    }

    fn build_turn_persistence(&self) -> Persistence {
        let store_cloned = Arc::clone(&self.store);
        let store_trait: Arc<dyn RunStore> = store_cloned;
        Persistence {
            store: store_trait,
            task_id: self.config.session_id.clone(),
            attempt_n: 1,
            model_label: format!(
                "{}:{}",
                self.config.provider_name().to_ascii_lowercase(),
                self.config.active_model()
            ),
            backend_settings: None,
        }
    }

    fn build_frontier_persistence(&self, provider: FrontierProvider, model: &str) -> Persistence {
        let store_cloned = Arc::clone(&self.store);
        let store_trait: Arc<dyn RunStore> = store_cloned;
        Persistence {
            store: store_trait,
            task_id: self.config.session_id.clone(),
            attempt_n: 1,
            model_label: format!("{}:{}", provider.as_str(), model),
            backend_settings: None,
        }
    }

    fn reconcile_after_cancel(
        &mut self,
        user_prompt: &str,
        pre_turn_snapshot: &Mutex<PreTurnSnapshotState>,
        delivered: &Arc<Mutex<DeliveredTracker>>,
        tool_phase_iter: u32,
    ) {
        self.last_raw_prompt_tokens = None;
        let snapshot_state = pre_turn_snapshot
            .lock()
            .map_or(PreTurnSnapshotState::Unavailable, |guard| guard.clone());
        if let Some(warning) = self.runtime.block_on(reconcile_cancelled_turn(
            self.store.as_ref(),
            &self.config.session_id,
            self.config.max_iterations,
            user_prompt,
            &snapshot_state,
            delivered,
            tool_phase_iter,
        )) {
            self.compaction_warnings
                .push(redact_text(&warning, &self.redaction_secrets));
        }
    }

    fn build_turn_run_config(
        &self,
        user_prompt: String,
        sink: Arc<VoiceEventSink>,
        cancel_signal: CancelSignal,
    ) -> RunConfig {
        let config = RunConfig::new(user_prompt, self.config.max_iterations)
            .with_system_prompt(self.effective_system_prompt.clone())
            .with_stop_policy(StopPolicy::EndTurn)
            .with_change_observer(Arc::new(NoopChangeObserver))
            .with_event_sink(sink)
            .with_cancel(cancel_signal)
            .with_compact_threshold_pct(self.config.compact_threshold_pct)
            .with_mcp_reports(self.mcp_reports.clone())
            .with_max_retries(0)
            .with_retry_backoff_base(Duration::ZERO);
        match &self.config.provider {
            TalosProvider::Ollama => config,
            TalosProvider::Anthropic(provider) => config.with_effort(provider.effort),
        }
    }

    fn build_frontier_run_config(
        &self,
        user_prompt: String,
        sink: Arc<FrontierVoiceEventSink>,
        cancel_signal: CancelSignal,
    ) -> RunConfig {
        let mut config = RunConfig::new(user_prompt, self.config.max_iterations)
            .with_system_prompt(self.frontier_system_prompt.clone())
            .with_stop_policy(StopPolicy::EndTurn)
            .with_change_observer(Arc::new(NoopChangeObserver))
            .with_event_sink(sink)
            .with_cancel(cancel_signal)
            .with_compact_threshold_pct(self.config.compact_threshold_pct)
            .with_mcp_reports(self.mcp_reports.clone())
            .with_max_retries(0)
            .with_retry_backoff_base(Duration::ZERO);
        if let Some(effort) = self.config.frontier.effort {
            config = config.with_effort(effort);
        }
        config
    }
}

struct PollSummary {
    delivered_any_text: bool,
    delivered_substantive_text: bool,
    cancelled: bool,
}

fn trigger_cancel(cancel_signal: &CancelSignal, cancel_tx: &watch::Sender<bool>) {
    cancel_signal.cancel();
    let _: bool = cancel_tx.send_replace(true);
}

fn emit_event_checking_cancel(
    event: ResponderEvent,
    turn_id: TurnId,
    cancel: &dyn CancelCheck,
    cancel_signal: &CancelSignal,
    cancel_tx: &watch::Sender<bool>,
    on_event: &mut dyn FnMut(ResponderEvent),
) -> bool {
    if cancel.is_cancelled(turn_id) {
        trigger_cancel(cancel_signal, cancel_tx);
        return true;
    }
    on_event(event);
    if cancel.is_cancelled(turn_id) {
        trigger_cancel(cancel_signal, cancel_tx);
        return true;
    }
    false
}

fn run_bridge_poll_loop(
    bridge_rx: &mpsc::Receiver<BridgeItem>,
    turn_id: TurnId,
    cancel: &dyn CancelCheck,
    cancel_signal: &CancelSignal,
    cancel_tx: &watch::Sender<bool>,
    delivered: &Arc<Mutex<DeliveredTracker>>,
    on_event: &mut dyn FnMut(ResponderEvent),
) -> PollSummary {
    let mut delivered_any_text = false;
    let mut delivered_substantive_text = false;
    let mut cancelled = false;

    loop {
        if cancel.is_cancelled(turn_id) {
            cancelled = true;
            trigger_cancel(cancel_signal, cancel_tx);
            break;
        }

        match bridge_rx.recv_timeout(CANCEL_POLL_SLICE) {
            Ok(BridgeItem::LocalTextDelta {
                iteration,
                text,
                ack,
            }) => {
                if cancel.is_cancelled(turn_id) {
                    cancelled = true;
                    trigger_cancel(cancel_signal, cancel_tx);
                    drop(ack);
                    break;
                }
                on_event(ResponderEvent::TextDelta(text.clone()));
                record_delivered_text(delivered, iteration, &text);
                delivered_any_text = true;
                if has_substantive_text(&text) {
                    delivered_substantive_text = true;
                }
                if cancel.is_cancelled(turn_id) {
                    cancelled = true;
                    trigger_cancel(cancel_signal, cancel_tx);
                    drop(ack);
                    break;
                }
                if ack.send(()).is_err() {
                    cancelled = true;
                    trigger_cancel(cancel_signal, cancel_tx);
                    break;
                }
            }
            Ok(BridgeItem::FrontierTextDelta { iteration, text }) => {
                if cancel.is_cancelled(turn_id) {
                    cancelled = true;
                    trigger_cancel(cancel_signal, cancel_tx);
                    break;
                }
                on_event(ResponderEvent::TextDelta(text.clone()));
                record_delivered_text(delivered, iteration, &text);
                delivered_any_text = true;
                if has_substantive_text(&text) {
                    delivered_substantive_text = true;
                }
                if cancel.is_cancelled(turn_id) {
                    cancelled = true;
                    trigger_cancel(cancel_signal, cancel_tx);
                    break;
                }
            }
            Ok(
                item @ (BridgeItem::VampTextDelta(_)
                | BridgeItem::SegmentDone
                | BridgeItem::TurnComplete),
            ) => {
                let event = match item {
                    BridgeItem::VampTextDelta(text) => ResponderEvent::TextDelta(text),
                    BridgeItem::SegmentDone => ResponderEvent::SegmentDone,
                    BridgeItem::TurnComplete => ResponderEvent::TurnComplete,
                    BridgeItem::LocalTextDelta { .. } | BridgeItem::FrontierTextDelta { .. } => {
                        continue;
                    }
                };
                if emit_event_checking_cancel(
                    event,
                    turn_id,
                    cancel,
                    cancel_signal,
                    cancel_tx,
                    on_event,
                ) {
                    cancelled = true;
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if cancel.is_cancelled(turn_id) {
                    cancelled = true;
                    trigger_cancel(cancel_signal, cancel_tx);
                }
                break;
            }
        }
    }

    PollSummary {
        delivered_any_text,
        delivered_substantive_text,
        cancelled,
    }
}

fn build_tool_ctx(workspace_root: Option<&Path>) -> Result<ToolCtx, PortError> {
    let workspace = if let Some(root) = workspace_root {
        Workspace::new(root, None).map_err(|err| {
            PortError::Failed(format!(
                "invalid TalosConfig workspace_root `{}`: {err}",
                root.display()
            ))
        })?
    } else {
        let temp_root = std::env::temp_dir();
        if let Ok(ws) = Workspace::new(temp_root, None) {
            ws
        } else {
            let cwd = std::env::current_dir().map_err(|err| {
                PortError::Failed(format!("failed to resolve working directory: {err}"))
            })?;
            Workspace::new(cwd, None).map_err(|err| {
                PortError::Failed(format!("failed to create ToolCtx workspace: {err}"))
            })?
        }
    };
    Ok(ToolCtx::new(Arc::new(workspace), Arc::new(StubOffloadSink)))
}

fn split_latest_user_prompt(
    messages: &[ChatMessage],
) -> Result<(String, Vec<ChatMessage>), PortError> {
    let Some((idx, msg)) = messages
        .iter()
        .enumerate()
        .rev()
        .find(|(_, msg)| msg.role == ChatRole::User)
    else {
        return Err(PortError::Failed(
            "TalosLlmClient::stream_response requires at least one user message".to_owned(),
        ));
    };
    let preceding = messages
        .get(..idx)
        .map_or_else(Vec::new, <[ChatMessage]>::to_vec);
    Ok((msg.content.clone(), preceding))
}

fn is_successful_loop_outcome(outcome: &LoopOutcome, delivered_any_text: bool) -> bool {
    match outcome {
        LoopOutcome::StoppedWithoutFinish => true,
        LoopOutcome::Finished(disposition) => match disposition {
            Disposition::Done { .. }
            | Disposition::AlreadySatisfied { .. }
            | Disposition::Answer { .. } => true,
            Disposition::Failed {
                mode: FailureMode::Truncated,
                ..
            } => delivered_any_text,
            Disposition::Blocked { .. }
            | Disposition::Failed {
                mode:
                    FailureMode::TransientInfra
                    | FailureMode::Loop
                    | FailureMode::BudgetExhausted
                    | FailureMode::PersistentToolError
                    | FailureMode::StoppedWithoutFinish
                    | FailureMode::FinishDiscipline
                    | FailureMode::AnswerSchemaExhausted,
                ..
            } => false,
        },
        LoopOutcome::Cancelled { .. }
        | LoopOutcome::MaxIterations
        | LoopOutcome::BudgetExhausted { .. }
        | LoopOutcome::BackendError(_) => false,
    }
}

fn is_transient_fallback_outcome(outcome: &LoopOutcome) -> bool {
    matches!(
        outcome,
        LoopOutcome::BackendError(BackendError::Transient {
            kind: TransientKind::RateLimit
                | TransientKind::Overloaded
                | TransientKind::ServerError
                | TransientKind::Network
                | TransientKind::Timeout,
            ..
        })
    )
}

fn map_loop_outcome_error(
    provider_label: &str,
    outcome: &LoopOutcome,
    delivered_any_text: bool,
) -> PortError {
    match outcome {
        LoopOutcome::Cancelled { .. } => PortError::Cancelled,
        LoopOutcome::StoppedWithoutFinish => PortError::Failed("turn already completed".to_owned()),
        LoopOutcome::Finished(disposition) => match disposition {
            Disposition::Done { .. }
            | Disposition::AlreadySatisfied { .. }
            | Disposition::Answer { .. } => PortError::Failed("turn already completed".to_owned()),
            Disposition::Blocked { decision_needed } => {
                PortError::Failed(format!("Talos turn blocked: {decision_needed}"))
            }
            Disposition::Failed {
                mode: FailureMode::Truncated,
                summary,
            } => {
                if delivered_any_text {
                    PortError::Failed("turn already completed".to_owned())
                } else {
                    PortError::Failed(summary.clone())
                }
            }
            Disposition::Failed {
                mode: FailureMode::TransientInfra,
                summary,
            } => PortError::Unavailable(summary.clone()),
            Disposition::Failed {
                mode:
                    mode @ (FailureMode::Loop
                    | FailureMode::BudgetExhausted
                    | FailureMode::PersistentToolError
                    | FailureMode::StoppedWithoutFinish
                    | FailureMode::FinishDiscipline
                    | FailureMode::AnswerSchemaExhausted),
                summary,
            } => PortError::Failed(format!("Talos turn failed ({mode:?}): {summary}")),
        },
        LoopOutcome::MaxIterations => {
            PortError::Failed("Talos turn exceeded max_iterations without completing".to_owned())
        }
        LoopOutcome::BudgetExhausted { summary } => {
            PortError::Failed(format!("Talos turn exhausted budget: {summary}"))
        }
        LoopOutcome::BackendError(err) => match err {
            BackendError::Cancelled { .. } => PortError::Cancelled,
            BackendError::Transient {
                kind: kind @ (TransientKind::Network | TransientKind::Timeout),
                ..
            } => PortError::Unavailable(format!(
                "{provider_label} transient backend failure ({kind:?})"
            )),
            BackendError::Transient {
                kind:
                    kind @ (TransientKind::RateLimit
                    | TransientKind::Overloaded
                    | TransientKind::ServerError),
                retry_after,
            } => PortError::Failed(format!(
                "{provider_label} backend failure ({kind:?}, retry_after={retry_after:?})"
            )),
            BackendError::ContextLengthExceeded => {
                PortError::Failed(format!("{provider_label} request exceeded context length"))
            }
            BackendError::Terminal {
                kind:
                    kind @ (TerminalKind::UsageLimit
                    | TerminalKind::Auth
                    | TerminalKind::BadRequest
                    | TerminalKind::UnknownModel
                    | TerminalKind::SchemaRejected
                    | TerminalKind::Other),
                message,
            } => PortError::Failed(format!(
                "{provider_label} terminal error ({kind:?}): {message}"
            )),
            BackendError::Protocol { message, .. } => {
                PortError::Failed(format!("{provider_label} protocol error: {message}"))
            }
        },
    }
}

fn map_loop_outcome(
    provider_label: &str,
    outcome: &LoopOutcome,
    delivered_any_text: bool,
    on_event: &mut dyn FnMut(ResponderEvent),
) -> Result<(), PortError> {
    if is_successful_loop_outcome(outcome, delivered_any_text) {
        on_event(ResponderEvent::TurnComplete);
        return Ok(());
    }
    Err(map_loop_outcome_error(
        provider_label,
        outcome,
        delivered_any_text,
    ))
}

// ============================================================================
// Worker orchestration + Tier-3 proactive and reactive prose compaction
// ============================================================================

enum WorkerOutcome {
    Completed {
        result: Box<RunResult>,
        warnings: Vec<String>,
    },
    Failed {
        error: PortError,
        warnings: Vec<String>,
    },
    WorkerPanicked,
}

impl WorkerOutcome {
    fn warnings(&self) -> &[String] {
        match self {
            Self::Completed { warnings, .. } | Self::Failed { warnings, .. } => warnings,
            Self::WorkerPanicked => &[],
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PreTurnSnapshot {
    pre_turn_msg_len: usize,
    turn_user_boundary: usize,
    pre_turn_last_user_blocks: usize,
}

#[derive(Debug, Clone)]
enum PreTurnSnapshotState {
    Unavailable,
    Empty,
    Loaded(PreTurnSnapshot),
    Failed(String),
}

async fn snapshot_pre_turn_store<S: RunStore + ?Sized>(
    store: &S,
    session_id: &str,
) -> PreTurnSnapshotState {
    let rid = run_id(session_id, 1);
    match store.load(&rid).await {
        Ok(Some(rec)) => {
            let pre_turn_msg_len = rec.messages.len();
            let (turn_user_boundary, pre_turn_last_user_blocks) = match rec.messages.last() {
                Some(Message::User { content }) => (pre_turn_msg_len, content.len()),
                Some(Message::Assistant { .. }) | None => (pre_turn_msg_len.saturating_add(1), 0),
            };
            PreTurnSnapshotState::Loaded(PreTurnSnapshot {
                pre_turn_msg_len,
                turn_user_boundary,
                pre_turn_last_user_blocks,
            })
        }
        Ok(None) => PreTurnSnapshotState::Empty,
        Err(err) => {
            PreTurnSnapshotState::Failed(format!("pre-turn SqliteRunStore snapshot failed: {err}"))
        }
    }
}

async fn rollback_failed_frontier_turn<S: RunStore + ?Sized>(
    store: &S,
    session_id: &str,
    user_prompt: &str,
    snapshot_state: &PreTurnSnapshotState,
) -> Result<(), String> {
    let rid = run_id(session_id, 1);
    match snapshot_state {
        PreTurnSnapshotState::Unavailable => Err("pre-turn snapshot unavailable".to_owned()),
        PreTurnSnapshotState::Failed(reason) => Err(reason.clone()),
        PreTurnSnapshotState::Empty => {
            let Some(mut record) = store
                .load(&rid)
                .await
                .map_err(|err| format!("store load failed: {err}"))?
            else {
                return Ok(());
            };
            let matches_single_user = matches!(
                record.messages.as_slice(),
                [Message::User { content }]
                    if matches!(content.as_slice(), [UserBlock::Text(text)] if text == user_prompt)
            );
            if !matches_single_user {
                return Err(
                    "unexpected SqliteRunStore contents after failed initial frontier turn"
                        .to_owned(),
                );
            }
            record.messages.clear();
            record.disposition = None;
            store
                .checkpoint(&rid, &record)
                .await
                .map_err(|err| format!("store checkpoint failed: {err}"))
        }
        PreTurnSnapshotState::Loaded(snapshot) => {
            let mut record = store
                .load(&rid)
                .await
                .map_err(|err| format!("store load failed: {err}"))?
                .ok_or_else(|| "prior RunRecord missing during frontier rollback".to_owned())?;

            if record.messages.len() == snapshot.pre_turn_msg_len.saturating_add(1) {
                let matches_appended_user = matches!(
                    record.messages.last(),
                    Some(Message::User { content })
                        if matches!(content.as_slice(), [UserBlock::Text(text)] if text == user_prompt)
                );
                if !matches_appended_user {
                    return Err("unexpected trailing message during frontier rollback".to_owned());
                }
                drop(record.messages.pop());
            } else if record.messages.len() == snapshot.pre_turn_msg_len
                && snapshot.pre_turn_last_user_blocks > 0
            {
                let Some(Message::User { content }) = record.messages.last_mut() else {
                    return Err(
                        "expected trailing user message during coalesced frontier rollback"
                            .to_owned(),
                    );
                };
                if content.len() == snapshot.pre_turn_last_user_blocks {
                    return Ok(());
                }
                if content.len() != snapshot.pre_turn_last_user_blocks.saturating_add(1) {
                    return Err(
                        "unexpected trailing user block count during coalesced frontier rollback"
                            .to_owned(),
                    );
                }
                let matches_prompt = matches!(
                    content.last(),
                    Some(UserBlock::Text(text)) if text == user_prompt
                );
                if !matches_prompt {
                    return Err(
                        "unexpected trailing user block text during coalesced frontier rollback"
                            .to_owned(),
                    );
                }
                drop(content.pop());
            } else if record.messages.len() == snapshot.pre_turn_msg_len {
                return Ok(());
            } else {
                return Err(format!(
                    "unexpected message count {} (snapshot {}) during frontier rollback",
                    record.messages.len(),
                    snapshot.pre_turn_msg_len
                ));
            }

            record.disposition = None;
            store
                .checkpoint(&rid, &record)
                .await
                .map_err(|err| format!("store checkpoint failed: {err}"))
        }
    }
}

fn store_pre_turn_snapshot(slot: &Mutex<PreTurnSnapshotState>, snapshot: PreTurnSnapshotState) {
    if let Ok(mut guard) = slot.lock() {
        *guard = snapshot;
    }
}

fn build_initial_cancelled_record(
    rid: &str,
    session_id: &str,
    max_iterations: u32,
    user_prompt: &str,
    delivered_text: String,
) -> RunRecord {
    let mut messages = vec![Message::User {
        content: vec![UserBlock::Text(user_prompt.to_owned())],
    }];
    if !delivered_text.is_empty() {
        messages.push(Message::Assistant {
            content: vec![ContentBlock::Text(delivered_text)],
        });
    }
    RunRecord {
        run_id: rid.to_owned(),
        schema_version: SCHEMA_VERSION,
        attempt_n: 1,
        task: Task {
            task_id: session_id.to_owned(),
            title: String::new(),
            description: user_prompt.to_owned(),
            acceptance_criteria: Vec::new(),
            files_in_scope: Vec::new(),
            scope_out: Vec::new(),
        },
        project_config: ProjectConfig {
            run_checks: BTreeMap::new(),
            model_routing_hint: None,
        },
        phase: Phase::InnerLoop,
        durable_facts: DurableFacts::default(),
        budgets: Budgets {
            consumed: BudgetConsumed::default(),
            limits: BudgetLimits {
                iterations: max_iterations,
                tokens: 0,
                cost_micros: 0,
                wall_clock_secs: 0,
            },
            wall_clock_start: format_rfc3339(SystemTime::now()),
        },
        last_gate_result: None,
        disposition: None,
        recovery_facts: None,
        backend_settings: None,
        compaction_facts: None,
        messages,
    }
}

fn reconcile_assistant_text_blocks(content: &mut Vec<ContentBlock>, delivered_text: String) {
    let first_text_pos = content
        .iter()
        .position(|block| matches!(block, ContentBlock::Text(_)));
    content.retain(|block| !matches!(block, ContentBlock::Text(_)));
    if !delivered_text.is_empty() {
        let insert_at = first_text_pos.unwrap_or(0).min(content.len());
        content.insert(insert_at, ContentBlock::Text(delivered_text));
    }
}

fn reconcile_existing_record(
    record: &mut RunRecord,
    snapshot: PreTurnSnapshot,
    delivered: &Arc<Mutex<DeliveredTracker>>,
    tool_phase_iter: u32,
) {
    let floor = snapshot.pre_turn_msg_len.min(record.messages.len());
    let safe_boundary = snapshot
        .turn_user_boundary
        .max(floor)
        .min(record.messages.len());
    let mut completed_boundary = safe_boundary;
    let mut completed_iters: u32 = 0;
    while matches!(
        (
            record.messages.get(completed_boundary),
            record.messages.get(completed_boundary.saturating_add(1)),
        ),
        (Some(Message::Assistant { .. }), Some(Message::User { .. }))
    ) {
        let iter_num = completed_iters.saturating_add(1);
        let delivered_text = read_delivered_for_iteration(delivered, iter_num);
        if let Some(Message::Assistant { content }) = record.messages.get_mut(completed_boundary) {
            reconcile_assistant_text_blocks(content, delivered_text);
        }
        completed_boundary = completed_boundary.saturating_add(2);
        completed_iters = iter_num;
    }
    let active_iter = completed_iters.saturating_add(1);

    if tool_phase_iter >= active_iter {
        if record.messages.len() > completed_boundary
            && let Some(Message::Assistant { content }) = record.messages.last_mut()
        {
            let delivered_text = read_delivered_for_iteration(delivered, active_iter);
            reconcile_assistant_text_blocks(content, delivered_text);
            let cancelled_results: Vec<UserBlock> = content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolCall(call) => Some(UserBlock::ToolResult {
                        call_id: call.id.clone(),
                        content: format!("tool `{}` cancelled by barge-in", call.name),
                        is_error: true,
                        images: Vec::new(),
                        documents: Vec::new(),
                    }),
                    ContentBlock::Text(_) | ContentBlock::Reasoning { .. } => None,
                })
                .collect();
            if !cancelled_results.is_empty() {
                record.messages.push(Message::User {
                    content: cancelled_results,
                });
            }
        }
    } else {
        record.messages.truncate(completed_boundary);
        let delivered_text = read_delivered_for_iteration(delivered, active_iter);
        if !delivered_text.is_empty() {
            record.messages.push(Message::Assistant {
                content: vec![ContentBlock::Text(delivered_text)],
            });
        }
    }
    record.disposition = None;
}

async fn reconcile_cancelled_turn<S: RunStore + ?Sized>(
    store: &S,
    session_id: &str,
    max_iterations: u32,
    user_prompt: &str,
    snapshot_state: &PreTurnSnapshotState,
    delivered: &Arc<Mutex<DeliveredTracker>>,
    tool_phase_iter: u32,
) -> Option<String> {
    let rid = run_id(session_id, 1);
    let snapshot = match snapshot_state {
        PreTurnSnapshotState::Unavailable => {
            return Some(
                "post-cancel SqliteRunStore reconciliation skipped: pre-turn snapshot unavailable"
                    .to_owned(),
            );
        }
        PreTurnSnapshotState::Failed(reason) => {
            return Some(format!(
                "post-cancel SqliteRunStore reconciliation skipped: {reason}"
            ));
        }
        PreTurnSnapshotState::Empty => None,
        PreTurnSnapshotState::Loaded(snapshot) => Some(*snapshot),
    };

    let loaded = match store.load(&rid).await {
        Ok(loaded) => loaded,
        Err(err) => return Some(format!("post-cancel SqliteRunStore load failed: {err}")),
    };

    let record = match (loaded, snapshot) {
        (None, None) => build_initial_cancelled_record(
            &rid,
            session_id,
            max_iterations,
            user_prompt,
            read_delivered_for_iteration(delivered, 1),
        ),
        (None, Some(_)) => {
            return Some(
                "post-cancel SqliteRunStore reconciliation skipped: prior record missing"
                    .to_owned(),
            );
        }
        (Some(mut record), maybe_snapshot) => {
            let effective = maybe_snapshot.unwrap_or(PreTurnSnapshot {
                pre_turn_msg_len: 0,
                turn_user_boundary: 1,
                pre_turn_last_user_blocks: 0,
            });
            reconcile_existing_record(&mut record, effective, delivered, tool_phase_iter);
            record
        }
    };

    store
        .checkpoint(&rid, &record)
        .await
        .err()
        .map(|err| format!("post-cancel SqliteRunStore checkpoint failed: {err}"))
}

struct CompactionContext<'a> {
    primary_backend: &'a PrimaryBackend,
    proactive: bool,
    http_client: &'a Client,
    chat_url: &'a str,
    model: &'a str,
    keep_alive: &'a KeepAlive,
    effective_num_ctx: u32,
    system_prompt: &'a str,
    tool_schemas: Vec<Value>,
    session_id: &'a str,
    compact_threshold_pct: u64,
    keep_recent: usize,
    store: &'a Arc<SqliteRunStore>,
    cancel_rx: watch::Receiver<bool>,
    last_raw_prompt_tokens: &'a AtomicU64,
}

#[expect(
    clippy::too_many_arguments,
    reason = "Coordinates pre-turn compaction, pre-turn snapshot, run_turn, and reactive recovery without wrapping a transient bundle struct"
)]
async fn execute_turn_with_compaction(
    backend: &PrimaryBackend,
    tools: &ToolRegistry,
    tool_ctx: &ToolCtx,
    run_config: &RunConfig,
    persistence: &Persistence,
    compactor: &CompactionContext<'_>,
    last_raw_prompt_tokens: Option<u64>,
    saw_tool_call: &AtomicBool,
    delivered: &Arc<Mutex<DeliveredTracker>>,
    pre_turn_snapshot: &Mutex<PreTurnSnapshotState>,
    user_prompt: &str,
) -> WorkerOutcome {
    let mut warnings = Vec::new();
    let mut effective_last_raw = last_raw_prompt_tokens;

    if compactor.proactive
        && compactor.compact_threshold_pct > 0
        && let Some(warning) =
            try_proactive_compaction(compactor, &mut effective_last_raw, user_prompt).await
    {
        warnings.push(warning);
    }

    let initial_snapshot =
        snapshot_pre_turn_store(compactor.store.as_ref(), compactor.session_id).await;
    store_pre_turn_snapshot(pre_turn_snapshot, initial_snapshot.clone());
    if let PreTurnSnapshotState::Failed(err) = initial_snapshot {
        return WorkerOutcome::Failed {
            error: PortError::Failed(err),
            warnings,
        };
    }

    let first_run = backend
        .run_turn(tools, tool_ctx, run_config, persistence)
        .await;
    let first_result = match first_run {
        Ok(res) => res,
        Err(err) => {
            return WorkerOutcome::Failed {
                error: PortError::Failed(format!("Talos SqliteRunStore error: {err}")),
                warnings,
            };
        }
    };

    let should_recover_reactively = compactor.compact_threshold_pct > 0
        && !*compactor.cancel_rx.borrow()
        && matches!(
            first_result.outcome,
            LoopOutcome::BackendError(BackendError::ContextLengthExceeded)
        )
        && first_result.stats.iterations == 1
        && !saw_tool_call.load(Ordering::SeqCst)
        && delivered_is_empty(delivered);

    if !should_recover_reactively {
        return WorkerOutcome::Completed {
            result: Box::new(first_result),
            warnings,
        };
    }

    if let Err(err) = try_reactive_compaction(compactor, user_prompt).await {
        return WorkerOutcome::Failed {
            error: err,
            warnings,
        };
    }

    let retry_snapshot =
        snapshot_pre_turn_store(compactor.store.as_ref(), compactor.session_id).await;
    store_pre_turn_snapshot(pre_turn_snapshot, retry_snapshot.clone());
    if let PreTurnSnapshotState::Failed(err) = retry_snapshot {
        return WorkerOutcome::Failed {
            error: PortError::Failed(err),
            warnings,
        };
    }

    match backend
        .run_turn(tools, tool_ctx, run_config, persistence)
        .await
    {
        Ok(retry_result) => WorkerOutcome::Completed {
            result: Box::new(retry_result),
            warnings,
        },
        Err(err) => WorkerOutcome::Failed {
            error: PortError::Failed(format!("Talos SqliteRunStore retry error: {err}")),
            warnings,
        },
    }
}

async fn try_proactive_compaction(
    compactor: &CompactionContext<'_>,
    last_raw_prompt_tokens: &mut Option<u64>,
    pending_user_prompt: &str,
) -> Option<String> {
    let rid = run_id(compactor.session_id, 1);
    let mut record = match compactor.store.load(&rid).await {
        Ok(Some(rec)) => rec,
        Ok(None) => return None,
        Err(err) => return Some(format!("proactive compaction store load failed: {err}")),
    };

    let split_idx = find_compaction_split_index(&record.messages, compactor.keep_recent)?;

    let occupancy = last_raw_prompt_tokens
        .filter(|&n| n > 0)
        .unwrap_or_else(|| {
            estimate_prompt_tokens_for_history(
                compactor.system_prompt,
                &record.messages,
                &compactor.tool_schemas,
                pending_user_prompt,
            )
        });

    if !should_compact(
        compactor.effective_num_ctx,
        occupancy,
        compactor.compact_threshold_pct,
    ) {
        return None;
    }

    let older_slice = record.messages.get(..split_idx).unwrap_or(&[]);
    let summary = match summarize_older_messages(compactor, older_slice).await {
        Ok(text) => text,
        Err(err) => {
            if *compactor.cancel_rx.borrow() {
                return None;
            }
            return Some(format!("proactive Tier-3 compaction skipped: {err}"));
        }
    };

    let tail = record.messages.get(split_idx..).unwrap_or(&[]);
    record.messages = build_compacted_messages(&summary, tail);

    if let Err(err) = compactor.store.checkpoint(&rid, &record).await {
        return Some(format!("proactive compaction checkpoint failed: {err}"));
    }

    *last_raw_prompt_tokens = None;
    compactor.last_raw_prompt_tokens.store(0, Ordering::SeqCst);
    None
}

async fn try_reactive_compaction(
    compactor: &CompactionContext<'_>,
    pending_user_prompt: &str,
) -> Result<(), PortError> {
    let rid = run_id(compactor.session_id, 1);
    let mut record = compactor
        .store
        .load(&rid)
        .await
        .map_err(|err| PortError::Failed(format!("reactive compaction load failed: {err}")))?
        .ok_or_else(|| {
            PortError::Failed("reactive compaction found no RunRecord to shrink".to_owned())
        })?;

    strip_trailing_pending_user_text(&mut record.messages, pending_user_prompt);

    let before_tokens = estimate_prompt_tokens_for_history(
        compactor.system_prompt,
        &record.messages,
        &compactor.tool_schemas,
        pending_user_prompt,
    );

    let Some(split_idx) = find_compaction_split_index(&record.messages, compactor.keep_recent)
    else {
        return Err(PortError::Failed(
            "reactive compaction could not find a safe user-turn split boundary".to_owned(),
        ));
    };

    let older_slice = record.messages.get(..split_idx).unwrap_or(&[]);
    let summary = summarize_older_messages(compactor, older_slice)
        .await
        .map_err(|err| PortError::Failed(format!("reactive compaction failed: {err}")))?;

    let tail = record.messages.get(split_idx..).unwrap_or(&[]);
    let compacted = build_compacted_messages(&summary, tail);
    let after_tokens = estimate_prompt_tokens_for_history(
        compactor.system_prompt,
        &compacted,
        &compactor.tool_schemas,
        pending_user_prompt,
    );

    if after_tokens >= before_tokens {
        return Err(PortError::Failed(format!(
            "reactive compaction failed to shrink prompt estimate ({before_tokens} -> {after_tokens})"
        )));
    }

    record.messages = compacted;
    record.disposition = None;
    compactor
        .store
        .checkpoint(&rid, &record)
        .await
        .map_err(|err| {
            PortError::Failed(format!("reactive compaction checkpoint failed: {err}"))
        })?;
    compactor.last_raw_prompt_tokens.store(0, Ordering::SeqCst);
    Ok(())
}

fn strip_trailing_pending_user_text(messages: &mut Vec<Message>, pending_user_prompt: &str) {
    let mut should_pop_message = false;
    if let Some(Message::User { content }) = messages.last_mut() {
        let matches_pending = matches!(
            content.last(),
            Some(UserBlock::Text(text)) if text == pending_user_prompt
        );
        if matches_pending {
            drop(content.pop());
            should_pop_message = content.is_empty();
        }
    }
    if should_pop_message {
        drop(messages.pop());
    }
}

fn is_plain_user_message(message: &Message) -> bool {
    match message {
        Message::User { content } => {
            !content.is_empty()
                && content
                    .iter()
                    .all(|block| matches!(block, UserBlock::Text(_)))
        }
        Message::Assistant { .. } => false,
    }
}

fn is_marked_summary_pair(messages: &[Message]) -> bool {
    let Some(Message::User {
        content: user_blocks,
    }) = messages.first()
    else {
        return false;
    };
    let Some(Message::Assistant {
        content: assistant_blocks,
    }) = messages.get(1)
    else {
        return false;
    };
    let user_matches = matches!(
        user_blocks.as_slice(),
        [UserBlock::Text(text)] if text.starts_with(SUMMARY_USER_PREFIX)
    );
    let assistant_matches = matches!(
        assistant_blocks.as_slice(),
        [ContentBlock::Text(text)] if text == SUMMARY_ASSISTANT_ACK
    );
    user_matches && assistant_matches
}

fn find_compaction_split_index(messages: &[Message], keep_recent: usize) -> Option<usize> {
    if messages.len() <= keep_recent {
        return None;
    }
    let candidate = messages.len().saturating_sub(keep_recent);
    let has_summary_prefix = is_marked_summary_pair(messages);
    for idx in (1..=candidate).rev() {
        if let Some(msg) = messages.get(idx)
            && is_plain_user_message(msg)
        {
            if has_summary_prefix && idx <= 2 {
                return None;
            }
            return Some(idx);
        }
    }
    None
}

fn build_compacted_messages(summary: &str, tail: &[Message]) -> Vec<Message> {
    let mut out = Vec::with_capacity(tail.len().saturating_add(2));
    out.push(Message::User {
        content: vec![UserBlock::Text(format!("{SUMMARY_USER_PREFIX}{summary}"))],
    });
    out.push(Message::Assistant {
        content: vec![ContentBlock::Text(SUMMARY_ASSISTANT_ACK.to_owned())],
    });
    out.extend(tail.iter().cloned());
    out
}

fn estimate_prompt_tokens_for_history(
    system_prompt: &str,
    messages: &[Message],
    tool_schemas: &[Value],
    pending_user_prompt: &str,
) -> u64 {
    let mut chars = 0_usize;
    if !system_prompt.trim().is_empty() {
        chars = chars.saturating_add(system_prompt.len());
    }
    for msg in messages {
        match msg {
            Message::User { content } => {
                for block in content {
                    match block {
                        UserBlock::Text(text) => chars = chars.saturating_add(text.len()),
                        UserBlock::ToolResult {
                            content: tool_content,
                            ..
                        } => {
                            chars = chars.saturating_add(tool_content.len());
                        }
                    }
                }
            }
            Message::Assistant { content } => {
                for block in content {
                    match block {
                        ContentBlock::Text(text) => chars = chars.saturating_add(text.len()),
                        ContentBlock::Reasoning { text, .. } => {
                            chars = chars.saturating_add(text.len());
                        }
                        ContentBlock::ToolCall(call) => {
                            chars = chars
                                .saturating_add(call.name.len())
                                .saturating_add(call.input.to_string().len());
                        }
                    }
                }
            }
        }
    }
    for schema in tool_schemas {
        chars = chars.saturating_add(schema.to_string().len());
    }
    chars = chars.saturating_add(pending_user_prompt.len());
    u64::try_from(chars / 4).unwrap_or(u64::MAX)
}

fn anthropic_params(max_tokens: u32) -> SamplingParams {
    SamplingParams {
        max_tokens,
        temperature: None,
        stop_sequences: Vec::new(),
        effort: None,
    }
}

fn anthropic_startup_error(error: &BackendError) -> PortError {
    match error {
        BackendError::Terminal {
            kind: TerminalKind::Auth,
            ..
        } => PortError::AuthRefused("Anthropic refused the API key".to_owned()),
        BackendError::Terminal {
            kind: TerminalKind::UnknownModel,
            ..
        } => PortError::UnknownModel("Anthropic did not recognize the configured model".to_owned()),
        BackendError::Transient {
            kind: TransientKind::Network | TransientKind::Timeout,
            ..
        } => PortError::Unavailable("Anthropic could not be reached".to_owned()),
        BackendError::Transient { .. }
        | BackendError::ContextLengthExceeded
        | BackendError::Terminal { .. }
        | BackendError::Cancelled { .. }
        | BackendError::Protocol { .. } => {
            PortError::Failed("Anthropic warm-up request failed".to_owned())
        }
    }
}

async fn summarize_older_messages(
    compactor: &CompactionContext<'_>,
    older: &[Message],
) -> Result<String, String> {
    let transcript = render_transcript_for_summary(older, compactor.effective_num_ctx);
    let user_msg = format!(
        "Summarize the following earlier conversation turns concisely for continuity:\n\n{transcript}"
    );
    if let PrimaryBackend::Anthropic(backend) = compactor.primary_backend {
        let messages = [Message::User {
            content: vec![UserBlock::Text(user_msg)],
        }];
        let request = TurnRequest {
            system: Some(COMPACT_SYSTEM_PROMPT),
            messages: &messages,
            tools: &[],
            params: &anthropic_params(4096),
        };
        let mut cancel_rx = compactor.cancel_rx.clone();
        if *cancel_rx.borrow_and_update() {
            return Err(CANCELLED_BACKEND_MSG.to_owned());
        }
        return tokio::select! {
            biased;
            () = wait_for_cancel(&mut cancel_rx) => Err(CANCELLED_BACKEND_MSG.to_owned()),
            result = backend.turn(&request) => {
                let summary = result.map_err(|_| "Anthropic summarizer request failed".to_owned())?.text();
                if summary.trim().is_empty() {
                    return Err("Anthropic summarizer returned an empty summary".to_owned());
                }
                Ok(summary.trim().to_owned())
            }
        };
    }
    let request = SummarizeChatRequest {
        model: compactor.model,
        messages: [
            SummarizeWireMessage {
                role: "system",
                content: COMPACT_SYSTEM_PROMPT,
            },
            SummarizeWireMessage {
                role: "user",
                content: &user_msg,
            },
        ],
        stream: false,
        think: false,
        keep_alive: compactor.keep_alive,
        options: WarmupOptions {
            num_ctx: compactor.effective_num_ctx,
        },
    };

    let mut cancel_rx = compactor.cancel_rx.clone();
    if *cancel_rx.borrow_and_update() {
        return Err(CANCELLED_BACKEND_MSG.to_owned());
    }

    let send_fut = compactor
        .http_client
        .post(compactor.chat_url)
        .json(&request)
        .send();

    let mut response = tokio::select! {
        biased;
        () = wait_for_cancel(&mut cancel_rx) => return Err(CANCELLED_BACKEND_MSG.to_owned()),
        res = send_fut => res.map_err(|err| format!("summarizer transport error: {err}"))?,
    };

    let status = response.status();
    if !status.is_success() {
        let detail = read_limited_error_text(&mut response, MAX_ERROR_BODY_BYTES).await;
        return Err(format!(
            "summarizer returned HTTP {}: {detail}",
            status.as_u16()
        ));
    }

    let body_bytes = tokio::select! {
        biased;
        () = wait_for_cancel(&mut cancel_rx) => return Err(CANCELLED_BACKEND_MSG.to_owned()),
        res = read_limited_body_bytes(&mut response, MAX_RESPONSE_BODY_BYTES) => {
            res.map_err(|err| format!("summarizer body read error: {err}"))?
        }
    };

    let parsed: OllamaChatResponse = serde_json::from_slice(&body_bytes)
        .map_err(|err| format!("summarizer returned invalid JSON: {err}"))?;
    if let Some(error_msg) = parsed.error {
        return Err(format!("summarizer returned error: {error_msg}"));
    }

    let summary = parsed
        .message
        .map(|msg| msg.content.trim().to_owned())
        .unwrap_or_default();
    if summary.is_empty() {
        return Err("summarizer returned empty summary".to_owned());
    }
    Ok(summary)
}

fn render_transcript_for_summary(messages: &[Message], effective_num_ctx: u32) -> String {
    let mut rendered = String::new();
    for msg in messages {
        match msg {
            Message::User { content } => {
                for block in content {
                    match block {
                        UserBlock::Text(text) => {
                            rendered.push_str("User: ");
                            rendered.push_str(text);
                            rendered.push('\n');
                        }
                        UserBlock::ToolResult {
                            call_id,
                            content: tool_content,
                            is_error,
                            ..
                        } => {
                            let prefix = if *is_error { "ToolError" } else { "ToolResult" };
                            rendered.push_str(prefix);
                            rendered.push_str(" (");
                            rendered.push_str(call_id);
                            rendered.push_str("): ");
                            rendered.push_str(tool_content);
                            rendered.push('\n');
                        }
                    }
                }
            }
            Message::Assistant { content } => {
                for block in content {
                    match block {
                        ContentBlock::Text(text) => {
                            rendered.push_str("Assistant: ");
                            rendered.push_str(text);
                            rendered.push('\n');
                        }
                        ContentBlock::ToolCall(call) => {
                            rendered.push_str("Assistant ToolCall ");
                            rendered.push_str(&call.name);
                            rendered.push_str(": ");
                            rendered.push_str(&call.input.to_string());
                            rendered.push('\n');
                        }
                        ContentBlock::Reasoning { .. } => {}
                    }
                }
            }
        }
    }

    let ctx_chars = usize::try_from(effective_num_ctx)
        .unwrap_or(usize::MAX / 4)
        .saturating_mul(3);
    let overhead = COMPACT_SYSTEM_PROMPT.len().saturating_add(256);
    let max_transcript_chars = ctx_chars.saturating_sub(overhead).max(128);

    if rendered.chars().count() <= max_transcript_chars {
        return rendered;
    }

    let marker = "\n...[truncated]...\n";
    let keep_chars = max_transcript_chars.saturating_sub(marker.chars().count());
    let mut truncated: String = rendered.chars().take(keep_chars).collect();
    truncated.push_str(marker);
    truncated
}

// ============================================================================
// Bridge + Event Sink + CancellableTool
// ============================================================================

enum BridgeItem {
    LocalTextDelta {
        iteration: u32,
        text: String,
        ack: mpsc::Sender<()>,
    },
    FrontierTextDelta {
        iteration: u32,
        text: String,
    },
    VampTextDelta(String),
    SegmentDone,
    TurnComplete,
}

fn has_substantive_text(text: &str) -> bool {
    text.chars().any(|ch| !ch.is_whitespace())
}

fn extract_tool_call_summary(
    tool_name: &str,
    input: &Value,
    local_tools: &BTreeSet<String>,
) -> Option<String> {
    if !local_tools.contains(tool_name) {
        return None;
    }
    let allowlist: &[&str] = match tool_name {
        RUN_SCRIPT_TOOL_NAME => &["script"],
        READ_FILE_TOOL_NAME | "list_files" | SEARCH_FILES_TOOL_NAME => {
            &["path", "pattern", "query"]
        }
        _ => return None,
    };
    let obj = input.as_object()?;
    let mut parts = Vec::new();
    for &key in allowlist {
        if let Some(value) = obj.get(key).and_then(Value::as_str) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                parts.push(format!("{key}={trimmed}"));
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(", "))
    }
}

struct FrontierVoiceEventSink {
    frontier_tx: tokio_mpsc::UnboundedSender<FrontierEvent>,
    cancel_signal: CancelSignal,
    frontier_delta_iters: Arc<Mutex<VecDeque<u32>>>,
    emitted_any_text: Arc<AtomicBool>,
    emitted_substantive_text: Arc<AtomicBool>,
    local_tool_names: Arc<BTreeSet<String>>,
    saw_tool_call: Arc<AtomicBool>,
    tool_phase_iter: Arc<AtomicU32>,
}

impl fmt::Debug for FrontierVoiceEventSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrontierVoiceEventSink")
            .field("emitted_any_text", &self.emitted_any_text)
            .field("emitted_substantive_text", &self.emitted_substantive_text)
            .field("saw_tool_call", &self.saw_tool_call)
            .field("tool_phase_iter", &self.tool_phase_iter)
            .finish_non_exhaustive()
    }
}

impl EngineEventSink for FrontierVoiceEventSink {
    fn on_event(&self, event: EngineEvent) {
        match event {
            EngineEvent::TextDelta { iteration, text } => {
                if self.cancel_signal.is_cancelled() || text.is_empty() {
                    return;
                }
                self.emitted_any_text.store(true, Ordering::SeqCst);
                if has_substantive_text(&text) {
                    self.emitted_substantive_text.store(true, Ordering::SeqCst);
                }
                if let Ok(mut queue) = self.frontier_delta_iters.lock() {
                    queue.push_back(iteration);
                }
                drop(self.frontier_tx.send(FrontierEvent::TextDelta(text)));
            }
            EngineEvent::ToolCallStarted {
                iteration,
                name,
                input,
                ..
            } => {
                self.saw_tool_call.store(true, Ordering::SeqCst);
                let _prev = self.tool_phase_iter.fetch_max(iteration, Ordering::SeqCst);
                let summary = extract_tool_call_summary(&name, &input, &self.local_tool_names);
                drop(
                    self.frontier_tx
                        .send(FrontierEvent::ToolCall { name, summary }),
                );
            }
            EngineEvent::ReasoningDelta { .. }
            | EngineEvent::AssistantTurn { .. }
            | EngineEvent::ToolCallResult { .. }
            | EngineEvent::CompactionStarted { .. }
            | EngineEvent::CompactionCompleted { .. }
            | EngineEvent::UserMessageInjected { .. } => {}
        }
    }
}

#[derive(Default)]
struct DeliveredTracker {
    by_iteration: BTreeMap<u32, String>,
    delivered_any: bool,
}

fn record_delivered_text(tracker: &Arc<Mutex<DeliveredTracker>>, iteration: u32, delta: &str) {
    if let Ok(mut guard) = tracker.lock()
        && !delta.is_empty()
    {
        guard.delivered_any = true;
        guard
            .by_iteration
            .entry(iteration)
            .or_default()
            .push_str(delta);
    }
}

fn read_delivered_for_iteration(tracker: &Arc<Mutex<DeliveredTracker>>, iteration: u32) -> String {
    match tracker.lock() {
        Ok(guard) => guard
            .by_iteration
            .get(&iteration)
            .cloned()
            .unwrap_or_default(),
        Err(_) => String::new(),
    }
}

fn delivered_is_empty(tracker: &Arc<Mutex<DeliveredTracker>>) -> bool {
    match tracker.lock() {
        Ok(guard) => !guard.delivered_any,
        Err(_) => true,
    }
}

struct VoiceEventSink {
    bridge_tx: mpsc::Sender<BridgeItem>,
    cancel_signal: CancelSignal,
    last_segment_done_iter: AtomicU32,
    tool_phase_iter: Arc<AtomicU32>,
    last_raw_prompt_tokens: Arc<AtomicU64>,
    saw_tool_call: Arc<AtomicBool>,
}

impl fmt::Debug for VoiceEventSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VoiceEventSink")
            .field("last_segment_done_iter", &self.last_segment_done_iter)
            .field("tool_phase_iter", &self.tool_phase_iter)
            .field("last_raw_prompt_tokens", &self.last_raw_prompt_tokens)
            .field("saw_tool_call", &self.saw_tool_call)
            .finish_non_exhaustive()
    }
}

impl EngineEventSink for VoiceEventSink {
    fn on_event(&self, event: EngineEvent) {
        match event {
            EngineEvent::TextDelta { iteration, text } => {
                if self.cancel_signal.is_cancelled() {
                    return;
                }
                let (ack_tx, ack_rx) = mpsc::channel();
                if self
                    .bridge_tx
                    .send(BridgeItem::LocalTextDelta {
                        iteration,
                        text,
                        ack: ack_tx,
                    })
                    .is_ok()
                {
                    let _ack: Result<(), mpsc::RecvError> = ack_rx.recv();
                }
            }
            EngineEvent::AssistantTurn {
                raw_prompt_tokens, ..
            } => {
                self.last_raw_prompt_tokens
                    .store(raw_prompt_tokens, Ordering::SeqCst);
            }
            EngineEvent::ToolCallStarted { iteration, .. } => {
                self.saw_tool_call.store(true, Ordering::SeqCst);
                let _prev = self.tool_phase_iter.fetch_max(iteration, Ordering::SeqCst);
                let prev = self
                    .last_segment_done_iter
                    .swap(iteration, Ordering::SeqCst);
                if prev != iteration {
                    drop(self.bridge_tx.send(BridgeItem::SegmentDone));
                }
            }
            EngineEvent::ReasoningDelta { .. }
            | EngineEvent::ToolCallResult { .. }
            | EngineEvent::CompactionStarted { .. }
            | EngineEvent::CompactionCompleted { .. }
            | EngineEvent::UserMessageInjected { .. } => {}
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct NoopChangeObserver;

#[async_trait]
impl ChangeObserver for NoopChangeObserver {
    async fn observe(&self, _root: &Path) -> TreeObservation {
        TreeObservation::Observed {
            porcelain: String::new(),
            head: None,
        }
    }

    fn label(&self) -> &'static str {
        "noop"
    }
}

struct CancellableTool {
    inner: Arc<dyn Tool>,
    cancel_rx: watch::Receiver<bool>,
}

#[async_trait]
impl Tool for CancellableTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn schema(&self) -> Value {
        self.inner.schema()
    }

    fn is_mcp(&self) -> bool {
        self.inner.is_mcp()
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolResult {
        let mut cancel_rx = self.cancel_rx.clone();
        if *cancel_rx.borrow_and_update() {
            return ToolResult::error(format!(
                "tool `{}` cancelled by barge-in",
                self.inner.name()
            ));
        }
        tokio::select! {
            biased;
            () = wait_for_cancel(&mut cancel_rx) => ToolResult::error(format!(
                "tool `{}` cancelled by barge-in",
                self.inner.name()
            )),
            result = self.inner.run(input, ctx) => result,
        }
    }
}

async fn wait_for_cancel(cancel_rx: &mut watch::Receiver<bool>) {
    while !*cancel_rx.borrow_and_update() {
        if cancel_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

// ============================================================================
// Non-streaming wire formats (warm_up and Tier-3 prose summarization)
// ============================================================================

#[derive(Serialize)]
struct WarmupChatRequest<'a> {
    model: &'a str,
    messages: Vec<Value>,
    stream: bool,
    think: bool,
    keep_alive: &'a KeepAlive,
    options: WarmupOptions,
}

#[derive(Serialize)]
struct WarmupOptions {
    num_ctx: u32,
}

#[derive(Serialize)]
struct SummarizeChatRequest<'a> {
    model: &'a str,
    messages: [SummarizeWireMessage<'a>; 2],
    stream: bool,
    think: bool,
    keep_alive: &'a KeepAlive,
    options: WarmupOptions,
}

#[derive(Serialize)]
struct SummarizeWireMessage<'a> {
    role: &'static str,
    content: &'a str,
}

#[derive(Deserialize)]
struct OllamaChatResponse {
    #[serde(default)]
    message: Option<OllamaChatMessage>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
struct OllamaChatMessage {
    #[serde(default)]
    content: String,
}

// ============================================================================
// HTTP helpers
// ============================================================================

fn map_reqwest_port_error(err: &reqwest::Error) -> PortError {
    if err.is_timeout() {
        PortError::Unavailable(format!("Ollama request timed out: {err}"))
    } else if err.is_connect() || err.is_request() {
        PortError::Unavailable(format!("Ollama transport error: {err}"))
    } else {
        PortError::Failed(format!("Ollama HTTP error: {err}"))
    }
}

async fn read_limited_body_bytes(
    response: &mut reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, reqwest::Error> {
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await? {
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
    Ok(buf)
}

async fn read_limited_error_text(response: &mut reqwest::Response, limit: usize) -> String {
    match read_limited_body_bytes(response, limit).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes).trim().to_owned(),
        Err(err) => format!("<failed to read error body: {err}>"),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    use harness::model::{AssistantTurn, StopReason, ToolCallRequest, Usage};
    use harness::run_record::Event;
    use harness::store::StoreError;
    use serde_json::json;

    use super::*;
    use crate::ActiveTurnCancel;
    use crate::llm::OllamaConfig;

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
        let body_slice = &raw[header_end..total_expected];
        let body_json: Value = if body_slice.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(body_slice).expect("request JSON body")
        };
        (request_line, body_json)
    }

    fn write_json_response(stream: &mut TcpStream, status: &str, body: &Value) {
        let bytes = serde_json::to_vec(body).expect("serialize response JSON");
        let hdr = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        );
        stream.write_all(hdr.as_bytes()).expect("write headers");
        stream.write_all(&bytes).expect("write body");
        stream.flush().expect("flush response");
    }

    fn write_chunked_ndjson(stream: &mut TcpStream, lines: &[&str]) {
        let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
        stream.write_all(headers.as_bytes()).expect("write headers");
        for line in lines {
            let frame = format!("{:x}\r\n{line}\r\n", line.len());
            stream.write_all(frame.as_bytes()).expect("write chunk");
            stream.flush().expect("flush chunk");
        }
        stream
            .write_all(b"0\r\n\r\n")
            .expect("write terminal chunk");
        stream.flush().expect("flush terminal");
    }

    fn spawn_loopback_server<F>(
        expected_requests: usize,
        mut handler: F,
    ) -> (String, thread::JoinHandle<()>)
    where
        F: FnMut(usize, TcpStream) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = listener.local_addr().expect("local addr");
        let handle = thread::spawn(move || {
            for idx in 0..expected_requests {
                let (stream, _) = listener.accept().expect("accept loopback connection");
                handler(idx, stream);
            }
        });
        (format!("http://{addr}"), handle)
    }

    fn spawn_dynamic_server<F>(mut handler: F) -> (String, Arc<AtomicBool>, thread::JoinHandle<()>)
    where
        F: FnMut(TcpStream) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking listener");
        let addr = listener.local_addr().expect("local addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream
                            .set_nonblocking(false)
                            .expect("restore blocking stream");
                        handler(stream);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => panic!("accept failed: {err}"),
                }
            }
        });
        (format!("http://{addr}"), stop, handle)
    }

    fn spawn_mock_mcp_server<F>(
        server_name: &'static str,
        tools: Value,
        mut on_call: F,
    ) -> (String, Arc<AtomicBool>, thread::JoinHandle<()>)
    where
        F: FnMut(TcpStream, Value) + Send + 'static,
    {
        spawn_dynamic_server(move |mut stream| {
            let (_line, body) = read_http_request(&mut stream);
            let method = body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match method {
                "initialize" => write_json_response(
                    &mut stream,
                    "200 OK",
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2025-11-25",
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": server_name, "version": "1.0"}
                        }
                    }),
                ),
                "notifications/initialized" => {
                    let ack =
                        "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    stream.write_all(ack.as_bytes()).expect("write 202");
                }
                "tools/list" => write_json_response(
                    &mut stream,
                    "200 OK",
                    &json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools}}),
                ),
                "tools/call" => on_call(stream, body),
                other => panic!("unexpected MCP method {other}"),
            }
        })
    }

    fn load_stored_record(client: &TalosLlmClient) -> RunRecord {
        let rid = run_id(&client.config().session_id, 1);
        client
            .runtime
            .block_on(client.store.load(&rid))
            .expect("load store record")
            .expect("RunRecord must exist")
    }

    fn seed_store_messages(client: &TalosLlmClient, messages: Vec<Message>) {
        let rid = run_id(&client.config().session_id, 1);
        let record = RunRecord {
            run_id: rid.clone(),
            schema_version: SCHEMA_VERSION,
            attempt_n: 1,
            task: Task {
                task_id: client.config().session_id.clone(),
                title: String::new(),
                description: String::new(),
                acceptance_criteria: Vec::new(),
                files_in_scope: Vec::new(),
                scope_out: Vec::new(),
            },
            project_config: ProjectConfig {
                run_checks: BTreeMap::new(),
                model_routing_hint: None,
            },
            phase: Phase::InnerLoop,
            durable_facts: DurableFacts::default(),
            budgets: Budgets {
                consumed: BudgetConsumed::default(),
                limits: BudgetLimits {
                    iterations: 8,
                    tokens: 0,
                    cost_micros: 0,
                    wall_clock_secs: 0,
                },
                wall_clock_start: "2026-12-18T00:00:00Z".to_owned(),
            },
            last_gate_result: None,
            disposition: None,
            recovery_facts: None,
            backend_settings: None,
            compaction_facts: None,
            messages,
        };
        client
            .runtime
            .block_on(client.store.checkpoint(&rid, &record))
            .expect("checkpoint seed RunRecord");
    }

    #[test]
    fn config_defaults_prompt_parity_and_send_bounds() {
        fn assert_llm_send_static<T: LlmClient + Send + 'static>() {}
        assert_llm_send_static::<TalosLlmClient>();

        let cfg = TalosConfig::default();
        assert_eq!(cfg.base_url, DEFAULT_OLLAMA_BASE_URL, "default base_url");
        assert_eq!(cfg.model, DEFAULT_OLLAMA_MODEL, "default model");
        assert_eq!(cfg.keep_alive, DEFAULT_KEEP_ALIVE, "default keep_alive");
        assert_eq!(cfg.think, ThinkLevel::Off, "default think level is Off");
        assert_eq!(cfg.num_ctx, None, "default num_ctx is None");
        assert_eq!(cfg.workspace_root, None, "default workspace_root is None");
        assert_eq!(
            cfg.allow_script_dir, None,
            "default allow_script_dir is None"
        );
        let default_client = TalosLlmClient::new(TalosConfig::default()).expect("default client");
        assert_eq!(
            default_client.script_dir(),
            None,
            "default client reports script_dir() == None"
        );
        assert_eq!(cfg.session_id, DEFAULT_TALOS_SESSION_ID, "default session");
        assert_eq!(
            cfg.max_iterations, DEFAULT_TALOS_MAX_ITERATIONS,
            "default max_iterations"
        );
        assert_eq!(
            cfg.compact_threshold_pct, DEFAULT_TALOS_COMPACT_THRESHOLD_PCT,
            "default compact_threshold_pct"
        );
        assert_eq!(
            cfg.compact_keep_recent_messages, DEFAULT_TALOS_COMPACT_KEEP_RECENT_MESSAGES,
            "default compact_keep_recent_messages"
        );
        assert!(cfg.validate().is_ok(), "default TalosConfig validates");

        let zero_pct = TalosConfig {
            compact_threshold_pct: 0,
            ..TalosConfig::default()
        };
        assert!(
            zero_pct.validate().is_ok(),
            "compact_threshold_pct == 0 disables compaction and must validate"
        );

        let vocab = vec!["Vortac".to_owned(), "vortac".to_owned(), "Talos".to_owned()];
        let ollama_cfg = OllamaConfig {
            system_prompt: "Base prompt.".to_owned(),
            vocabulary: vocab.clone(),
            ..OllamaConfig::default()
        };
        let talos_cfg = TalosConfig {
            system_prompt: "Base prompt.".to_owned(),
            vocabulary: vocab,
            ..TalosConfig::default()
        };
        assert_eq!(
            talos_cfg.effective_system_prompt(),
            ollama_cfg.effective_system_prompt(),
            "TalosConfig and OllamaConfig must share identical effective_system_prompt output"
        );
    }

    #[test]
    fn config_validation_rejects_invalid_fields() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let missing_scripts = dir.path().join("no-such-scripts");
        let regular_script_file = dir.path().join("not-a-dir.py");
        std::fs::write(&regular_script_file, "print('hi')\n").expect("write regular file");

        let invalid_cases = [
            TalosConfig {
                base_url: String::new(),
                ..TalosConfig::default()
            },
            TalosConfig {
                base_url: "https://127.0.0.1:11434".to_owned(),
                ..TalosConfig::default()
            },
            TalosConfig {
                base_url: "http://".to_owned(),
                ..TalosConfig::default()
            },
            TalosConfig {
                base_url: "http://127.0.0.1:11434/bad url".to_owned(),
                ..TalosConfig::default()
            },
            TalosConfig {
                model: "   ".to_owned(),
                ..TalosConfig::default()
            },
            TalosConfig {
                keep_alive: " ".to_owned(),
                ..TalosConfig::default()
            },
            TalosConfig {
                keep_alive: "not-a-duration".to_owned(),
                ..TalosConfig::default()
            },
            TalosConfig {
                session_id: "  ".to_owned(),
                ..TalosConfig::default()
            },
            TalosConfig {
                workspace_root: Some(PathBuf::new()),
                ..TalosConfig::default()
            },
            TalosConfig {
                workspace_root: Some(PathBuf::from("   ")),
                ..TalosConfig::default()
            },
            TalosConfig {
                allow_script_dir: Some(PathBuf::new()),
                ..TalosConfig::default()
            },
            TalosConfig {
                allow_script_dir: Some(PathBuf::from("   ")),
                ..TalosConfig::default()
            },
            TalosConfig {
                allow_script_dir: Some(missing_scripts),
                ..TalosConfig::default()
            },
            TalosConfig {
                allow_script_dir: Some(regular_script_file),
                ..TalosConfig::default()
            },
            TalosConfig {
                num_ctx: Some(0),
                ..TalosConfig::default()
            },
            TalosConfig {
                max_iterations: 0,
                ..TalosConfig::default()
            },
            TalosConfig {
                compact_keep_recent_messages: 0,
                ..TalosConfig::default()
            },
            TalosConfig {
                mcp_connect_timeout: Duration::ZERO,
                ..TalosConfig::default()
            },
            TalosConfig {
                connect_timeout: Duration::ZERO,
                ..TalosConfig::default()
            },
            TalosConfig {
                read_timeout: Duration::ZERO,
                ..TalosConfig::default()
            },
        ];

        for invalid in invalid_cases {
            assert!(
                matches!(invalid.validate(), Err(PortError::Failed(_))),
                "invalid TalosConfig must return PortError::Failed: {invalid:?}"
            );
            assert!(
                matches!(TalosLlmClient::new(invalid), Err(PortError::Failed(_))),
                "TalosLlmClient::new must reject invalid TalosConfig"
            );
        }
    }

    #[test]
    fn warm_up_clamps_advertised_num_ctx_and_falls_back_on_probe_failure() {
        // Advertised 131_072 clamps down to 32_768
        let (tx1, rx1) = mpsc::channel();
        let (url1, s1) = spawn_loopback_server(2, move |idx, mut stream| {
            tx1.send(read_http_request(&mut stream))
                .expect("send captured request");
            if idx == 0 {
                write_json_response(
                    &mut stream,
                    "200 OK",
                    &json!({
                        "model_info": {
                            "general.architecture": "qwen3moe",
                            "qwen3moe.context_length": 131_072_u32
                        }
                    }),
                );
            } else {
                write_json_response(&mut stream, "200 OK", &json!({"done": true}));
            }
        });
        let mut c1 = TalosLlmClient::new(TalosConfig {
            base_url: format!("{url1}/"),
            ..TalosConfig::default()
        })
        .expect("construct client 1");
        c1.warm_up().expect("warm_up 1 succeeds");
        s1.join().expect("server 1 joins");
        assert_eq!(
            c1.effective_num_ctx(),
            DEFAULT_TALOS_NUM_CTX,
            "131_072 advertised num_ctx clamps to 32_768"
        );
        let (show_line, _) = rx1.recv().expect("captured /api/show");
        let (chat_line, chat_body) = rx1.recv().expect("captured /api/chat");
        assert!(
            show_line.starts_with("POST /api/show "),
            "first call probes /api/show: {show_line}"
        );
        assert!(
            chat_line.starts_with("POST /api/chat "),
            "second call warms /api/chat: {chat_line}"
        );
        assert_eq!(
            chat_body["stream"],
            Value::Bool(false),
            "warm_up stream=false"
        );
        assert_eq!(
            chat_body["think"],
            Value::Bool(false),
            "warm_up think=false"
        );
        assert_eq!(
            chat_body["keep_alive"], DEFAULT_KEEP_ALIVE,
            "keep_alive matches"
        );
        assert_eq!(
            chat_body["options"]["num_ctx"], DEFAULT_TALOS_NUM_CTX,
            "warm_up pins clamped num_ctx"
        );

        // Probe failure falls back to 32_768
        let (url3, s3) = spawn_loopback_server(2, move |idx, mut stream| {
            drop(read_http_request(&mut stream));
            if idx == 0 {
                write_json_response(
                    &mut stream,
                    "500 Internal Server Error",
                    &json!({"error": "show failed"}),
                );
            } else {
                write_json_response(&mut stream, "200 OK", &json!({"done": true}));
            }
        });
        let mut c3 = TalosLlmClient::new(TalosConfig {
            base_url: url3,
            ..TalosConfig::default()
        })
        .expect("construct client 3");
        c3.warm_up().expect("warm_up 3 falls back cleanly");
        s3.join().expect("server 3 joins");
        assert_eq!(
            c3.effective_num_ctx(),
            DEFAULT_TALOS_NUM_CTX,
            "/api/show failure falls back to 32_768"
        );
    }

    #[test]
    fn warm_up_preserves_smaller_advertised_and_explicit_num_ctx() {
        // Advertised 16_384 clamps to 16_384
        let (tx2, rx2) = mpsc::channel();
        let (url2, s2) = spawn_loopback_server(2, move |idx, mut stream| {
            tx2.send(read_http_request(&mut stream))
                .expect("send captured request");
            if idx == 0 {
                write_json_response(
                    &mut stream,
                    "200 OK",
                    &json!({
                        "model_info": {
                            "general.architecture": "llama",
                            "llama.context_length": 16_384_u32
                        }
                    }),
                );
            } else {
                write_json_response(&mut stream, "200 OK", &json!({"done": true}));
            }
        });
        let mut c2 = TalosLlmClient::new(TalosConfig {
            base_url: url2,
            ..TalosConfig::default()
        })
        .expect("construct client 2");
        c2.warm_up().expect("warm_up 2 succeeds");
        s2.join().expect("server 2 joins");
        assert_eq!(
            c2.effective_num_ctx(),
            16_384,
            "smaller advertised num_ctx (16_384) is preserved"
        );
        drop(rx2.recv().expect("show"));
        let (_, body2) = rx2.recv().expect("chat");
        assert_eq!(
            body2["options"]["num_ctx"], 16_384,
            "warm_up sends smaller clamped num_ctx"
        );

        // Explicit Some(65_536) skips /api/show and preserves verbatim
        let (tx4, rx4) = mpsc::channel();
        let (url4, s4) = spawn_loopback_server(1, move |_, mut stream| {
            tx4.send(read_http_request(&mut stream))
                .expect("capture warm_up");
            write_json_response(&mut stream, "200 OK", &json!({"done": true}));
        });
        let mut c4 = TalosLlmClient::new(TalosConfig {
            base_url: url4,
            num_ctx: Some(65_536),
            ..TalosConfig::default()
        })
        .expect("construct client 4");
        c4.warm_up().expect("warm_up 4 succeeds");
        s4.join().expect("server 4 joins");
        assert_eq!(
            c4.effective_num_ctx(),
            65_536,
            "explicit num_ctx preserved verbatim"
        );
        let (line4, body4) = rx4.recv().expect("single /api/chat request");
        assert!(
            line4.starts_with("POST /api/chat "),
            "explicit num_ctx skips /api/show: {line4}"
        );
        assert_eq!(
            body4["options"]["num_ctx"], 65_536,
            "explicit num_ctx sent on warm_up"
        );
    }

    #[test]
    fn streaming_handles_split_utf8_eof_flush_and_truncated_length() {
        // UTF-8 multi-byte char split across two TCP writes + trailing EOF line without '\n'
        let (url1, s1) = spawn_loopback_server(1, move |_, mut stream| {
            drop(read_http_request(&mut stream));
            let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n";
            stream.write_all(headers.as_bytes()).expect("write headers");
            let full_line1 = "{\"message\":{\"content\":\"Price €5\"},\"done\":false}\n";
            let euro_pos = full_line1.find('€').expect("euro byte offset");
            let split_at = euro_pos.saturating_add(1);
            stream
                .write_all(&full_line1.as_bytes()[..split_at])
                .expect("write first half of split utf8");
            stream.flush().expect("flush half");
            thread::sleep(Duration::from_millis(15));
            stream
                .write_all(&full_line1.as_bytes()[split_at..])
                .expect("write second half of split utf8");
            let eof_line = "{\"message\":{\"content\":\" ok\"},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":20,\"eval_count\":4}";
            stream
                .write_all(eof_line.as_bytes())
                .expect("write trailing line without newline");
            stream.flush().expect("flush eof");
        });
        let mut client1 = TalosLlmClient::new(TalosConfig {
            base_url: url1,
            ..TalosConfig::default()
        })
        .expect("construct client 1");
        let turn1 = TurnId::new(1);
        let cancel1 = ActiveTurnCancel::with_active(turn1);
        let mut ev1 = Vec::new();
        client1
            .stream_response(turn1, &[ChatMessage::user("hi")], &cancel1, &mut |e| {
                ev1.push(e);
            })
            .expect("split utf8 + EOF flush succeeds");
        s1.join().expect("server 1 joins");
        assert_eq!(
            ev1,
            vec![
                ResponderEvent::TextDelta("Price €5".to_owned()),
                ResponderEvent::TextDelta(" ok".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "split UTF-8 and trailing EOF line delivered cleanly"
        );

        // done_reason: "length" WITH delivered text succeeds cleanly
        let (url2, s2) = spawn_loopback_server(1, move |_, mut stream| {
            drop(read_http_request(&mut stream));
            write_chunked_ndjson(
                &mut stream,
                &[
                    "{\"message\":{\"content\":\"Short answer.\"},\"done\":false}\n",
                    "{\"message\":{\"content\":\"\"},\"done\":true,\"done_reason\":\"length\",\"prompt_eval_count\":10,\"eval_count\":5}\n",
                ],
            );
        });
        let mut client2 = TalosLlmClient::new(TalosConfig {
            base_url: url2,
            ..TalosConfig::default()
        })
        .expect("construct client 2");
        let mut ev2 = Vec::new();
        client2
            .stream_response(turn1, &[ChatMessage::user("hi")], &cancel1, &mut |e| {
                ev2.push(e);
            })
            .expect("truncated with delivered text completes cleanly");
        s2.join().expect("server 2 joins");
        assert_eq!(
            ev2,
            vec![
                ResponderEvent::TextDelta("Short answer.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "truncated-with-text emits TurnComplete"
        );
    }

    #[test]
    fn streaming_maps_empty_length_error_payload_oversized_line_and_unreachable_port() {
        let turn1 = TurnId::new(1);
        let cancel1 = ActiveTurnCancel::with_active(turn1);

        // done_reason: "length" WITHOUT delivered text -> PortError::Failed
        let (url3, s3) = spawn_loopback_server(1, move |_, mut stream| {
            drop(read_http_request(&mut stream));
            write_chunked_ndjson(
                &mut stream,
                &[
                    "{\"message\":{\"content\":\"\",\"thinking\":\"hmm\"},\"done\":true,\"done_reason\":\"length\"}\n",
                ],
            );
        });
        let mut client3 = TalosLlmClient::new(TalosConfig {
            base_url: url3,
            ..TalosConfig::default()
        })
        .expect("construct client 3");
        let mut ev3 = Vec::new();
        let res3 = client3.stream_response(turn1, &[ChatMessage::user("hi")], &cancel1, &mut |e| {
            ev3.push(e);
        });
        s3.join().expect("server 3 joins");
        assert!(
            matches!(res3, Err(PortError::Failed(_))),
            "truncated with zero text must fail: {res3:?}"
        );
        assert!(ev3.is_empty(), "no events emitted on empty truncated turn");

        // Mid-stream {"error": "..."} -> PortError::Failed
        let (url4, s4) = spawn_loopback_server(1, move |_, mut stream| {
            drop(read_http_request(&mut stream));
            write_chunked_ndjson(&mut stream, &["{\"error\":\"model runner died\"}\n"]);
        });
        let mut client4 = TalosLlmClient::new(TalosConfig {
            base_url: url4,
            ..TalosConfig::default()
        })
        .expect("construct client 4");
        let res4 =
            client4.stream_response(turn1, &[ChatMessage::user("hi")], &cancel1, &mut |_| {});
        s4.join().expect("server 4 joins");
        assert!(
            matches!(res4, Err(PortError::Failed(ref msg)) if msg.contains("model runner died")),
            "mid-stream error maps to PortError::Failed: {res4:?}"
        );

        // Malformed NDJSON line -> PortError::Failed
        let (url5, s5) = spawn_loopback_server(1, move |_, mut stream| {
            drop(read_http_request(&mut stream));
            write_chunked_ndjson(&mut stream, &["{not json\n"]);
        });
        let mut client5 = TalosLlmClient::new(TalosConfig {
            base_url: url5,
            ..TalosConfig::default()
        })
        .expect("construct client 5");
        let res5 =
            client5.stream_response(turn1, &[ChatMessage::user("hi")], &cancel1, &mut |_| {});
        s5.join().expect("server 5 joins");
        assert!(
            matches!(res5, Err(PortError::Failed(_))),
            "malformed NDJSON line must fail: {res5:?}"
        );

        // Truncated NDJSON stream ending before done: true -> PortError::Failed
        let (url5b, s5b) = spawn_loopback_server(1, move |_, mut stream| {
            drop(read_http_request(&mut stream));
            write_chunked_ndjson(
                &mut stream,
                &["{\"message\":{\"content\":\"partial\"},\"done\":false}\n"],
            );
        });
        let mut client5b = TalosLlmClient::new(TalosConfig {
            base_url: url5b,
            ..TalosConfig::default()
        })
        .expect("construct client 5b");
        let res5b =
            client5b.stream_response(turn1, &[ChatMessage::user("hi")], &cancel1, &mut |_| {});
        s5b.join().expect("server 5b joins");
        assert!(
            matches!(res5b, Err(PortError::Failed(_))),
            "truncated NDJSON stream before done: true must fail: {res5b:?}"
        );

        // Unreachable port -> PortError::Unavailable
        let probe = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let closed_addr = probe.local_addr().expect("local addr");
        drop(probe);
        let mut client6 = TalosLlmClient::new(TalosConfig {
            base_url: format!("http://{closed_addr}"),
            connect_timeout: Duration::from_millis(200),
            read_timeout: Duration::from_millis(200),
            ..TalosConfig::default()
        })
        .expect("construct client 6");
        let res6 =
            client6.stream_response(turn1, &[ChatMessage::user("hi")], &cancel1, &mut |_| {});
        assert!(
            matches!(res6, Err(PortError::Unavailable(_))),
            "closed loopback port must map to PortError::Unavailable: {res6:?}"
        );
    }

    #[test]
    fn thinking_deltas_are_isolated_from_on_event_and_echoed_on_next_turn() {
        let (tx, rx) = mpsc::channel();
        let (url, server) = spawn_loopback_server(2, move |idx, mut stream| {
            tx.send(read_http_request(&mut stream))
                .expect("capture request");
            if idx == 0 {
                write_chunked_ndjson(
                    &mut stream,
                    &[
                        "{\"message\":{\"content\":\"\",\"thinking\":\"step 1 \"},\"done\":false}\n",
                        "{\"message\":{\"content\":\"\",\"thinking\":\"step 2\"},\"done\":false}\n",
                        "{\"message\":{\"content\":\"Final reply.\"},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":12,\"eval_count\":4}\n",
                    ],
                );
            } else {
                write_chunked_ndjson(
                    &mut stream,
                    &[
                        "{\"message\":{\"content\":\"Turn two.\"},\"done\":true,\"done_reason\":\"stop\"}\n",
                    ],
                );
            }
        });

        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: url,
            think: ThinkLevel::Low,
            ..TalosConfig::default()
        })
        .expect("construct client");
        let turn1 = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn1);
        let mut events = Vec::new();
        client
            .stream_response(turn1, &[ChatMessage::user("first")], &cancel, &mut |e| {
                events.push(e);
            })
            .expect("turn 1 succeeds");
        assert_eq!(
            events,
            vec![
                ResponderEvent::TextDelta("Final reply.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "thinking deltas must NEVER leak into ResponderEvent::TextDelta"
        );

        let record = load_stored_record(&client);
        assert!(
            matches!(
                record.messages.get(1),
                Some(Message::Assistant { content }) if matches!(
                    content.as_slice(),
                    [ContentBlock::Reasoning { text, opaque: None }, ContentBlock::Text(reply)]
                    if text == "step 1 step 2" && reply == "Final reply."
                )
            ),
            "SqliteRunStore persists Reasoning followed by Text: {:?}",
            record.messages
        );

        let turn2 = TurnId::new(2);
        cancel.set_active(turn2);
        let mut events2 = Vec::new();
        client
            .stream_response(turn2, &[ChatMessage::user("second")], &cancel, &mut |e| {
                events2.push(e);
            })
            .expect("turn 2 succeeds");
        server.join().expect("server joins");

        let (_, req1) = rx.recv().expect("req 1");
        let (_, second_req) = rx.recv().expect("req 2");
        assert_eq!(
            req1["think"], "low",
            "ThinkLevel::Low serializes to \"low\""
        );
        let msgs2 = second_req["messages"].as_array().expect("req2 messages");
        assert_eq!(
            msgs2[2]["role"], "assistant",
            "prior assistant message in turn 2"
        );
        assert_eq!(
            msgs2[2]["thinking"], "step 1 step 2",
            "turn 2 echoes prior reasoning back on assistant.thinking"
        );
    }

    fn mcp_server_cfg(name: &str, url: String) -> McpServerConfig {
        McpServerConfig {
            name: name.to_owned(),
            url,
            bearer_token: None,
            headers: Vec::new(),
        }
    }

    #[test]
    fn fail_open_mcp_connect_and_multi_iteration_parallel_tool_calls() {
        let broken_probe = TcpListener::bind("127.0.0.1:0").expect("bind port");
        let broken_addr = broken_probe.local_addr().expect("addr");
        drop(broken_probe);

        let tool_call_count = Arc::new(AtomicUsize::new(0));
        let tool_call_count_srv = Arc::clone(&tool_call_count);
        let tools_json = json!([
            {"name": "lookup_city", "description": "City temp", "inputSchema": {"type": "object"}},
            {"name": "lookup_time", "description": "City time", "inputSchema": {"type": "object"}}
        ]);
        let (mcp_url, mcp_stop, mcp_handle) = spawn_mock_mcp_server(
            "test-mcp",
            tools_json,
            move |mut stream, body| {
                let _prev = tool_call_count_srv.fetch_add(1, Ordering::SeqCst);
                let id = body.get("id").cloned().unwrap_or(Value::Null);
                let name = body["params"]["name"].as_str().unwrap_or("");
                let city = body["params"]["arguments"]["city"].as_str().unwrap_or("");
                write_json_response(
                    &mut stream,
                    "200 OK",
                    &json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": format!("{name}:{city}")}], "isError": false}}),
                );
            },
        );

        let (ollama_tx, ollama_rx) = mpsc::channel();
        let (ollama_url, ollama_server) = spawn_loopback_server(2, move |idx, mut stream| {
            ollama_tx
                .send(read_http_request(&mut stream))
                .expect("capture req");
            let ndjson = if idx == 0 {
                "{\"message\":{\"content\":\"Let me check.\",\"tool_calls\":[{\"function\":{\"name\":\"lookup_city\",\"arguments\":{\"city\":\"Boston\"}}},{\"function\":{\"name\":\"lookup_time\",\"arguments\":{\"city\":\"Boston\"}}}]},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":50,\"eval_count\":10}\n"
            } else {
                "{\"message\":{\"content\":\"Boston is 68 degrees.\"},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":90,\"eval_count\":6}\n"
            };
            write_chunked_ndjson(&mut stream, &[ndjson]);
        });

        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: ollama_url,
            mcp_servers: vec![
                mcp_server_cfg("broken", format!("http://{broken_addr}/mcp")),
                mcp_server_cfg("healthy", mcp_url),
            ],
            mcp_connect_timeout: Duration::from_secs(2),
            ..TalosConfig::default()
        })
        .expect("fail-open MCP connect succeeds");

        assert_eq!(client.mcp_reports().len(), 2, "two MCP reports recorded");
        assert!(
            matches!(client.mcp_reports().first(), Some(McpConnectReport::Failed { name, .. }) if name == "broken"),
            "broken server recorded as Failed"
        );

        let turn_id = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn_id);
        let mut events = Vec::new();
        client
            .stream_response(
                turn_id,
                &[ChatMessage::user("Boston?")],
                &cancel,
                &mut |e| events.push(e),
            )
            .expect("multi-iteration MCP tool turn succeeds");

        ollama_server.join().expect("ollama server joins");
        mcp_stop.store(true, Ordering::SeqCst);
        mcp_handle.join().expect("mcp server joins");

        assert_eq!(
            tool_call_count.load(Ordering::SeqCst),
            2,
            "both MCP tools ran"
        );
        assert_eq!(
            events,
            vec![
                ResponderEvent::TextDelta("Let me check.".to_owned()),
                ResponderEvent::SegmentDone,
                ResponderEvent::TextDelta("Boston is 68 degrees.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "SegmentDone emitted once per tool-call iteration"
        );
        drop(ollama_rx.recv().expect("iter 1 req"));
        let (_, iter2_req) = ollama_rx.recv().expect("iter 2 req");
        assert!(
            iter2_req["messages"]
                .as_array()
                .expect("iter 2 messages")
                .iter()
                .any(|m| m["role"] == "tool" && m["tool_name"] == "lookup_city"),
            "iter 2 includes lookup_city tool result"
        );
    }

    #[test]
    fn mid_speech_barge_in_persists_exact_delivered_text_and_clears_raw_tokens() {
        let (tx, rx) = mpsc::channel();
        let (chunk2_gate_tx, chunk2_gate_rx) = mpsc::channel();
        let (url, server) = spawn_loopback_server(2, move |idx, mut stream| {
            tx.send(read_http_request(&mut stream))
                .expect("capture req");
            if idx == 0 {
                let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                stream.write_all(headers.as_bytes()).expect("write headers");
                let first = "{\"message\":{\"content\":\"Spoken part. \"},\"done\":false}\n";
                let f1 = format!("{:x}\r\n{first}\r\n", first.len());
                stream.write_all(f1.as_bytes()).expect("write first");
                stream.flush().expect("flush first");
                // Hold chunk 2 until caller cancels inside on_event for chunk 1 so we
                // deterministically prove consume_line halts before unspoken chunks/tools.
                let _go: Result<(), mpsc::RecvError> = chunk2_gate_rx.recv();
                let second = "{\"message\":{\"content\":\"Unspoken tail.\",\"tool_calls\":[{\"function\":{\"name\":\"noop\",\"arguments\":{}}}]},\"done\":true}\n";
                let f2 = format!("{:x}\r\n{second}\r\n", second.len());
                drop(stream.write_all(f2.as_bytes()));
                drop(stream.write_all(b"0\r\n\r\n"));
                drop(stream.flush());
            } else {
                write_chunked_ndjson(
                    &mut stream,
                    &[
                        "{\"message\":{\"content\":\"Continued.\"},\"done\":true,\"done_reason\":\"stop\"}\n",
                    ],
                );
            }
        });

        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: url,
            ..TalosConfig::default()
        })
        .expect("construct client");
        client.last_raw_prompt_tokens = Some(12_345);

        let turn1 = TurnId::new(10);
        let cancel = Arc::new(ActiveTurnCancel::with_active(turn1));
        let cancel_on_delta = Arc::clone(&cancel);
        let mut events1 = Vec::new();
        let first_err = client.stream_response(
            turn1,
            &[ChatMessage::user("Tell me everything")],
            cancel.as_ref(),
            &mut |ev| {
                events1.push(ev);
                assert!(
                    cancel_on_delta.cancel_turn(turn1),
                    "first delta cancels active turn"
                );
                let _sent: bool = chunk2_gate_tx.send(()).is_ok();
            },
        );
        assert_eq!(
            first_err,
            Err(PortError::Cancelled),
            "mid-speech barge-in returns PortError::Cancelled"
        );
        assert_eq!(
            events1,
            vec![ResponderEvent::TextDelta("Spoken part. ".to_owned())],
            "only first delta delivered to on_event"
        );
        assert_eq!(
            client.last_raw_prompt_tokens, None,
            "mid-speech cancel clears last_raw_prompt_tokens to None"
        );

        let record = load_stored_record(&client);
        assert!(
            matches!(
                record.messages.as_slice(),
                [Message::User { .. }, Message::Assistant { content }]
                if matches!(content.as_slice(), [ContentBlock::Text(text)] if text == "Spoken part. ")
            ),
            "only exact caller-delivered spoken text persisted without tool calls: {:?}",
            record.messages
        );

        let turn2 = TurnId::new(11);
        cancel.set_active(turn2);
        client
            .stream_response(
                turn2,
                &[ChatMessage::user("Actually go on")],
                cancel.as_ref(),
                &mut |_| {},
            )
            .expect("turn 2 succeeds");
        server.join().expect("server joins");

        drop(rx.recv().expect("req 1"));
        let (_, second_req) = rx.recv().expect("req 2");
        assert_eq!(
            second_req["messages"][2]["content"], "Spoken part. ",
            "turn 2 sees exact persisted spoken partial text"
        );
    }

    #[test]
    fn pre_token_clean_cancel_omits_empty_assistant_and_coalesces_next_turn() {
        let (tx, rx) = mpsc::channel();
        let (url, server) = spawn_loopback_server(2, move |idx, mut stream| {
            tx.send(read_http_request(&mut stream))
                .expect("capture req");
            if idx == 0 {
                let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\n\r\n";
                stream.write_all(headers.as_bytes()).expect("write headers");
                let thinking = "{\"message\":{\"content\":\"\",\"thinking\":\"thinking...\"},\"done\":false}\n";
                let frame = format!("{:x}\r\n{thinking}\r\n", thinking.len());
                stream.write_all(frame.as_bytes()).expect("write thinking");
                stream.flush().expect("flush thinking");
                let mut probe = [0_u8; 1];
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .expect("set read timeout");
                drop(stream.read(&mut probe));
            } else {
                write_chunked_ndjson(
                    &mut stream,
                    &[
                        "{\"message\":{\"content\":\"Coalesced answer.\"},\"done\":true,\"done_reason\":\"stop\"}\n",
                    ],
                );
            }
        });

        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: url,
            read_timeout: Duration::from_secs(5),
            ..TalosConfig::default()
        })
        .expect("construct client");

        let turn1 = TurnId::new(20);
        let cancel = Arc::new(ActiveTurnCancel::with_active(turn1));
        let cancel_bg = Arc::clone(&cancel);
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            assert!(cancel_bg.cancel_turn(turn1), "cancel pre-token turn");
        });

        let mut events1 = Vec::new();
        let first_err = client.stream_response(
            turn1,
            &[ChatMessage::user("first question")],
            cancel.as_ref(),
            &mut |e| events1.push(e),
        );
        canceller.join().expect("canceller joins");
        assert_eq!(
            first_err,
            Err(PortError::Cancelled),
            "pre-token cancel returns PortError::Cancelled"
        );
        assert!(events1.is_empty(), "zero visible events emitted");

        let record = load_stored_record(&client);
        assert_eq!(
            record.messages.len(),
            1,
            "pre-token cancel must NOT persist an empty assistant message: {:?}",
            record.messages
        );

        let turn2 = TurnId::new(21);
        cancel.set_active(turn2);
        client
            .stream_response(
                turn2,
                &[ChatMessage::user("second question")],
                cancel.as_ref(),
                &mut |_| {},
            )
            .expect("coalesced turn 2 succeeds");
        server.join().expect("server joins");

        drop(rx.recv().expect("req 1"));
        let (_, second_req) = rx.recv().expect("req 2");
        let msgs2 = second_req["messages"].as_array().expect("req 2 msgs");
        assert_eq!(
            msgs2.len(),
            2,
            "system + single coalesced user message: {msgs2:?}"
        );
        assert_eq!(
            msgs2[1]["content"], "first question\n\nsecond question",
            "second question coalesced onto pre-token cancelled user message"
        );
    }

    #[test]
    fn barge_in_during_stalled_mcp_tool_call_aborts_immediately_with_paired_history() {
        let tools_json = json!([{
            "name": "slow_tool",
            "description": "Stalls forever",
            "inputSchema": {"type": "object"}
        }]);
        let (mcp_url, mcp_stop, mcp_handle) =
            spawn_mock_mcp_server("slow-mcp", tools_json, |mut stream, _body| {
                let mut probe = [0_u8; 1];
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .expect("set read timeout");
                drop(stream.read(&mut probe));
            });

        let (ollama_url, ollama_server) = spawn_loopback_server(1, move |_, mut stream| {
            drop(read_http_request(&mut stream));
            write_chunked_ndjson(
                &mut stream,
                &[
                    "{\"message\":{\"content\":\"\",\"tool_calls\":[{\"function\":{\"name\":\"slow_tool\",\"arguments\":{}}}]},\"done\":true,\"done_reason\":\"stop\"}\n",
                ],
            );
        });

        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: ollama_url,
            mcp_servers: vec![McpServerConfig {
                name: "slow".to_owned(),
                url: mcp_url,
                bearer_token: None,
                headers: Vec::new(),
            }],
            ..TalosConfig::default()
        })
        .expect("construct client");

        let turn1 = TurnId::new(30);
        let cancel = Arc::new(ActiveTurnCancel::with_active(turn1));
        let cancel_bg = Arc::clone(&cancel);
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            assert!(
                cancel_bg.cancel_turn(turn1),
                "cancel while MCP tools/call is stalled"
            );
        });

        let started = Instant::now();
        let mut events = Vec::new();
        let res = client.stream_response(
            turn1,
            &[ChatMessage::user("run slow tool")],
            cancel.as_ref(),
            &mut |e| events.push(e),
        );
        let elapsed = started.elapsed();
        canceller.join().expect("canceller joins");
        ollama_server.join().expect("ollama server joins");
        mcp_stop.store(true, Ordering::SeqCst);
        mcp_handle.join().expect("mcp server joins");

        assert_eq!(
            res,
            Err(PortError::Cancelled),
            "barge-in during stalled MCP tool call returns PortError::Cancelled"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "stalled MCP tool call cancelled promptly (took {elapsed:?})"
        );
        assert_eq!(
            events,
            vec![ResponderEvent::SegmentDone],
            "SegmentDone emitted when tool call started before cancel"
        );

        let record = load_stored_record(&client);
        assert_eq!(
            record.messages.len(),
            3,
            "User -> Assistant(ToolCall) -> User(ToolResult) cleanly paired: {:?}",
            record.messages
        );
        assert!(
            matches!(
                record.messages.get(2),
                Some(Message::User { content }) if matches!(
                    content.as_slice(),
                    [UserBlock::ToolResult { is_error: true, content: msg, .. }] if msg.contains("cancelled")
                )
            ),
            "persisted ToolResult marks cancelled tool call: {:?}",
            record.messages
        );
    }

    #[test]
    fn sqlite_run_store_persists_continuity_across_reopened_on_disk_client() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let db_path = dir.path().join("voice_session.sqlite");

        let (tx, rx) = mpsc::channel();
        let (url, server) = spawn_loopback_server(2, move |idx, mut stream| {
            tx.send(read_http_request(&mut stream))
                .expect("capture req");
            if idx == 0 {
                write_chunked_ndjson(
                    &mut stream,
                    &[
                        "{\"message\":{\"content\":\"Nice to meet you, Alice.\"},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":10,\"eval_count\":5}\n",
                    ],
                );
            } else {
                write_chunked_ndjson(
                    &mut stream,
                    &[
                        "{\"message\":{\"content\":\"Your name is Alice.\"},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":20,\"eval_count\":5}\n",
                    ],
                );
            }
        });

        let cfg = TalosConfig {
            base_url: url,
            session_id: "disk-sess".to_owned(),
            store_path: Some(db_path),
            ..TalosConfig::default()
        };

        let mut client1 = TalosLlmClient::new(cfg.clone()).expect("open client 1");
        let turn1 = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn1);
        client1
            .stream_response(
                turn1,
                &[ChatMessage::user("My name is Alice.")],
                &cancel,
                &mut |_| {},
            )
            .expect("turn 1 succeeds");
        drop(client1);

        let mut client2 = TalosLlmClient::new(cfg).expect("reopen client 2 from disk");
        let turn2 = TurnId::new(2);
        cancel.set_active(turn2);
        let mut events2 = Vec::new();
        client2
            .stream_response(
                turn2,
                &[ChatMessage::user("What is my name?")],
                &cancel,
                &mut |e| events2.push(e),
            )
            .expect("turn 2 succeeds on reopened client");
        server.join().expect("server joins");

        assert_eq!(
            events2,
            vec![
                ResponderEvent::TextDelta("Your name is Alice.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "reopened client streamed turn 2"
        );
        drop(rx.recv().expect("req 1"));
        let (_, second_req) = rx.recv().expect("req 2");
        let msgs2 = second_req["messages"].as_array().expect("req 2 messages");
        assert_eq!(
            msgs2[1]["content"], "My name is Alice.",
            "turn 1 user restored"
        );
        assert_eq!(
            msgs2[2]["content"], "Nice to meet you, Alice.",
            "turn 1 assistant restored"
        );
        assert_eq!(
            msgs2[3]["content"], "What is my name?",
            "turn 2 user appended"
        );
    }

    fn sample_tool_history() -> Vec<Message> {
        vec![
            Message::User {
                content: vec![UserBlock::Text("A".repeat(400))],
            },
            Message::Assistant {
                content: vec![ContentBlock::Text("B".repeat(400))],
            },
            Message::User {
                content: vec![UserBlock::Text("Check Boston".to_owned())],
            },
            Message::Assistant {
                content: vec![ContentBlock::ToolCall(ToolCallRequest {
                    id: "c1".to_owned(),
                    name: "weather".to_owned(),
                    input: json!({"city": "Boston"}),
                })],
            },
            Message::User {
                content: vec![UserBlock::ToolResult {
                    call_id: "c1".to_owned(),
                    content: "72F".to_owned(),
                    is_error: false,
                    images: Vec::new(),
                    documents: Vec::new(),
                }],
            },
            Message::Assistant {
                content: vec![ContentBlock::Text("It is 72F.".to_owned())],
            },
        ]
    }

    #[test]
    fn proactive_tier3_compaction_snaps_boundaries_and_suppresses_summary_loops() {
        let (tx, rx) = mpsc::channel();
        let (url, server) = spawn_loopback_server(3, move |idx, mut stream| {
            tx.send(read_http_request(&mut stream))
                .expect("capture req");
            if idx == 0 {
                write_json_response(
                    &mut stream,
                    "200 OK",
                    &json!({"message": {"content": "Boston weather 72F."}, "done": true}),
                );
            } else {
                write_chunked_ndjson(
                    &mut stream,
                    &[
                        "{\"message\":{\"content\":\"Ack.\"},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":0,\"eval_count\":2}\n",
                    ],
                );
            }
        });

        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: url,
            num_ctx: Some(400),
            compact_threshold_pct: 50,
            compact_keep_recent_messages: 3,
            ..TalosConfig::default()
        })
        .expect("construct client");

        seed_store_messages(&client, sample_tool_history());

        let turn1 = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn1);
        client
            .stream_response(turn1, &[ChatMessage::user("next")], &cancel, &mut |_| {})
            .expect("turn 1 succeeds");
        assert_eq!(
            client.last_raw_prompt_tokens, None,
            "zero raw_prompt_tokens clears to None"
        );

        let record_after_1 = load_stored_record(&client);
        assert!(
            is_marked_summary_pair(&record_after_1.messages),
            "starts with marked summary pair"
        );
        assert!(
            matches!(
                record_after_1.messages.get(2),
                Some(Message::User { content }) if matches!(content.as_slice(), [UserBlock::Text(t)] if t == "Check Boston")
            ),
            "split snapped backward past ToolResult to plain Message::User"
        );

        client.config.compact_keep_recent_messages = 6;
        let turn2 = TurnId::new(2);
        cancel.set_active(turn2);
        client
            .stream_response(turn2, &[ChatMessage::user("another")], &cancel, &mut |_| {})
            .expect("turn 2 succeeds");
        server.join().expect("server joins");

        let (_, sum_req) = rx.recv().expect("summarizer request");
        assert_eq!(
            sum_req["stream"],
            Value::Bool(false),
            "summarizer stream=false"
        );
        assert_eq!(
            sum_req["think"],
            Value::Bool(false),
            "summarizer think=false"
        );
        let (_, chat1_req) = rx.recv().expect("chat 1 request");
        let (_, chat2_req) = rx.recv().expect("chat 2 request");
        assert_eq!(
            chat2_req["messages"][1]["content"], chat1_req["messages"][1]["content"],
            "summary-loop suppression kept existing summary without re-summarizing"
        );
    }

    #[test]
    fn proactive_tier3_compaction_fails_open_on_empty_summary_and_honors_disable_flag() {
        let turn1 = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn1);
        let long_history = vec![
            Message::User {
                content: vec![UserBlock::Text("A".repeat(1200))],
            },
            Message::Assistant {
                content: vec![ContentBlock::Text("B".repeat(1200))],
            },
            Message::User {
                content: vec![UserBlock::Text("C".to_owned())],
            },
            Message::Assistant {
                content: vec![ContentBlock::Text("D".to_owned())],
            },
        ];

        // Fail-open on empty summary leaves history untouched and records warning
        let (url_err, s_err) = spawn_loopback_server(2, move |idx, mut stream| {
            drop(read_http_request(&mut stream));
            if idx == 0 {
                write_json_response(
                    &mut stream,
                    "200 OK",
                    &json!({"message": {"content": "   "}, "done": true}),
                );
            } else {
                write_chunked_ndjson(
                    &mut stream,
                    &[
                        "{\"message\":{\"content\":\"Still works.\"},\"done\":true,\"done_reason\":\"stop\"}\n",
                    ],
                );
            }
        });
        let mut client_failopen = TalosLlmClient::new(TalosConfig {
            base_url: url_err,
            num_ctx: Some(1_000),
            compact_threshold_pct: 50,
            compact_keep_recent_messages: 2,
            ..TalosConfig::default()
        })
        .expect("construct failopen client");
        seed_store_messages(&client_failopen, long_history.clone());
        client_failopen
            .stream_response(turn1, &[ChatMessage::user("hello")], &cancel, &mut |_| {})
            .expect("proactive compaction failure fails open");
        s_err.join().expect("failopen server joins");
        assert_eq!(
            client_failopen.compaction_warnings().len(),
            1,
            "fail-open compaction records warning"
        );
        assert!(
            !is_marked_summary_pair(&load_stored_record(&client_failopen).messages),
            "history untouched when proactive summarizer returned empty summary"
        );

        // compact_threshold_pct == 0 disables proactive compaction completely
        let (url_off, s_off) = spawn_loopback_server(1, move |_, mut stream| {
            drop(read_http_request(&mut stream));
            write_chunked_ndjson(
                &mut stream,
                &[
                    "{\"message\":{\"content\":\"No compact.\"},\"done\":true,\"done_reason\":\"stop\"}\n",
                ],
            );
        });
        let mut client_off = TalosLlmClient::new(TalosConfig {
            base_url: url_off,
            num_ctx: Some(1_000),
            compact_threshold_pct: 0,
            compact_keep_recent_messages: 2,
            ..TalosConfig::default()
        })
        .expect("construct disabled client");
        seed_store_messages(&client_off, long_history);
        client_off.last_raw_prompt_tokens = Some(999);
        client_off
            .stream_response(turn1, &[ChatMessage::user("hello")], &cancel, &mut |_| {})
            .expect("disabled compaction skips straight to turn");
        s_off.join().expect("disabled server joins");
    }

    #[test]
    fn reactive_context_length_exceeded_recovers_once_via_tier3_compaction() {
        let turn1 = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn1);
        let big_history = vec![
            Message::User {
                content: vec![UserBlock::Text("X".repeat(500))],
            },
            Message::Assistant {
                content: vec![ContentBlock::Text("Y".repeat(500))],
            },
            Message::User {
                content: vec![UserBlock::Text("recent user".to_owned())],
            },
            Message::Assistant {
                content: vec![ContentBlock::Text("recent assistant".to_owned())],
            },
        ];

        // Case 1: Iteration-1 ContextLengthExceeded recovers via Tier-3 compaction and retries once
        let (tx1, rx1) = mpsc::channel();
        let (url1, s1) = spawn_loopback_server(2, move |idx, mut stream| {
            tx1.send(read_http_request(&mut stream))
                .expect("capture req");
            if idx == 0 {
                write_json_response(
                    &mut stream,
                    "200 OK",
                    &json!({"message": {"content": "Compact."}, "done": true}),
                );
            } else {
                write_chunked_ndjson(
                    &mut stream,
                    &[
                        "{\"message\":{\"content\":\"Recovered!\"},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":50,\"eval_count\":3}\n",
                    ],
                );
            }
        });
        let mut client1 = TalosLlmClient::new(TalosConfig {
            base_url: url1,
            system_prompt: String::new(),
            num_ctx: Some(250),
            compact_threshold_pct: 99,
            compact_keep_recent_messages: 2,
            ..TalosConfig::default()
        })
        .expect("construct reactive client");
        seed_store_messages(&client1, big_history.clone());
        client1.last_raw_prompt_tokens = Some(10);

        let mut events1 = Vec::new();
        client1
            .stream_response(
                turn1,
                &[ChatMessage::user("final ask")],
                &cancel,
                &mut |e| events1.push(e),
            )
            .expect("reactive recovery retries once and succeeds");
        s1.join().expect("reactive server 1 joins");
        assert_eq!(
            events1,
            vec![
                ResponderEvent::TextDelta("Recovered!".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "reactive recovery streamed retried answer"
        );
        drop(rx1.recv().expect("summarizer req"));
        let (_, retry_req) = rx1.recv().expect("retried chat req");
        let retry_msgs = retry_req["messages"].as_array().expect("retried messages");
        assert_eq!(
            retry_msgs[0]["role"], "system",
            "upstream OllamaBackend prepends system message at index 0"
        );
        assert_eq!(
            retry_msgs[1]["content"],
            format!("{SUMMARY_USER_PREFIX}Compact."),
            "retried request uses compacted summary"
        );
        assert_eq!(
            retry_msgs.last().expect("last")["content"],
            "final ask",
            "pending user prompt is preserved once after stripping + retry"
        );
    }

    #[test]
    fn reactive_context_length_exceeded_fails_closed_on_non_shrinking_summary() {
        let turn1 = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn1);
        let (url2, s2) = spawn_loopback_server(1, move |_, mut stream| {
            drop(read_http_request(&mut stream));
            write_json_response(
                &mut stream,
                "200 OK",
                &json!({"message": {"content": "Z".repeat(2000)}, "done": true}),
            );
        });
        let mut client2 = TalosLlmClient::new(TalosConfig {
            base_url: url2,
            system_prompt: String::new(),
            num_ctx: Some(250),
            compact_threshold_pct: 99,
            compact_keep_recent_messages: 2,
            ..TalosConfig::default()
        })
        .expect("construct non-shrinking client");
        seed_store_messages(
            &client2,
            vec![
                Message::User {
                    content: vec![UserBlock::Text("X".repeat(500))],
                },
                Message::Assistant {
                    content: vec![ContentBlock::Text("Y".repeat(500))],
                },
                Message::User {
                    content: vec![UserBlock::Text("recent user".to_owned())],
                },
                Message::Assistant {
                    content: vec![ContentBlock::Text("recent assistant".to_owned())],
                },
            ],
        );
        client2.last_raw_prompt_tokens = Some(10);
        let non_shrink_err = client2.stream_response(
            turn1,
            &[ChatMessage::user("final ask")],
            &cancel,
            &mut |_| {},
        );
        s2.join().expect("server 2 joins");
        assert!(
            matches!(non_shrink_err, Err(PortError::Failed(ref msg)) if msg.contains("shrink")),
            "non-shrinking reactive summary must fail closed: {non_shrink_err:?}"
        );
    }

    #[test]
    fn reactive_context_length_exceeded_fails_closed_when_disabled_or_on_iteration_2() {
        let turn1 = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn1);

        // Case 1: compact_threshold_pct == 0 fails closed on ContextLengthExceeded
        let mut client3 = TalosLlmClient::new(TalosConfig {
            base_url: "http://127.0.0.1:1".to_owned(),
            system_prompt: String::new(),
            num_ctx: Some(250),
            compact_threshold_pct: 0,
            compact_keep_recent_messages: 2,
            ..TalosConfig::default()
        })
        .expect("construct disabled reactive client");
        seed_store_messages(
            &client3,
            vec![
                Message::User {
                    content: vec![UserBlock::Text("X".repeat(500))],
                },
                Message::Assistant {
                    content: vec![ContentBlock::Text("Y".repeat(500))],
                },
                Message::User {
                    content: vec![UserBlock::Text("recent".to_owned())],
                },
                Message::Assistant {
                    content: vec![ContentBlock::Text("ok".to_owned())],
                },
            ],
        );
        let disabled_err = client3.stream_response(
            turn1,
            &[ChatMessage::user("final ask")],
            &cancel,
            &mut |_| {},
        );
        assert!(
            matches!(disabled_err, Err(PortError::Failed(_))),
            "ContextLengthExceeded with compact_threshold_pct == 0 must fail closed: {disabled_err:?}"
        );

        // Case 2: Iteration 2+ ContextLengthExceeded (after tool call in iter 1) fails closed
        let tools_json = json!([{
            "name": "huge_tool",
            "description": "Returns huge output",
            "inputSchema": {"type": "object"}
        }]);
        let (mcp_url, mcp_stop, mcp_handle) =
            spawn_mock_mcp_server("big-mcp", tools_json, |mut stream, body| {
                let id = body.get("id").cloned().unwrap_or(Value::Null);
                write_json_response(
                    &mut stream,
                    "200 OK",
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{"type": "text", "text": "H".repeat(2000)}],
                            "isError": false
                        }
                    }),
                );
            });
        let (url4, s4) = spawn_loopback_server(1, move |_, mut stream| {
            drop(read_http_request(&mut stream));
            write_chunked_ndjson(
                &mut stream,
                &[
                    "{\"message\":{\"content\":\"\",\"tool_calls\":[{\"function\":{\"name\":\"huge_tool\",\"arguments\":{}}}]},\"done\":true,\"done_reason\":\"stop\"}\n",
                ],
            );
        });
        let mut client4 = TalosLlmClient::new(TalosConfig {
            base_url: url4,
            system_prompt: String::new(),
            num_ctx: Some(300),
            compact_threshold_pct: 99,
            mcp_servers: vec![McpServerConfig {
                name: "big".to_owned(),
                url: mcp_url,
                bearer_token: None,
                headers: Vec::new(),
            }],
            ..TalosConfig::default()
        })
        .expect("construct iter2 overflow client");
        let iter2_err = client4.stream_response(
            turn1,
            &[ChatMessage::user("run huge tool")],
            &cancel,
            &mut |_| {},
        );
        s4.join().expect("server 4 joins");
        mcp_stop.store(true, Ordering::SeqCst);
        mcp_handle.join().expect("mcp joins");
        assert!(
            matches!(iter2_err, Err(PortError::Failed(_))),
            "iteration 2+ ContextLengthExceeded must fail closed: {iter2_err:?}"
        );
    }

    #[test]
    fn reactive_compaction_fails_closed_on_summarizer_http_error_and_empty_summary() {
        let turn1 = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn1);
        let big_history = vec![
            Message::User {
                content: vec![UserBlock::Text("X".repeat(500))],
            },
            Message::Assistant {
                content: vec![ContentBlock::Text("Y".repeat(500))],
            },
            Message::User {
                content: vec![UserBlock::Text("recent".to_owned())],
            },
            Message::Assistant {
                content: vec![ContentBlock::Text("ok".to_owned())],
            },
        ];

        // Case 1: Summarizer returns HTTP 500 -> fail closed without retry
        let (url_500, s_500) = spawn_loopback_server(1, move |_, mut stream| {
            drop(read_http_request(&mut stream));
            write_json_response(
                &mut stream,
                "500 Internal Server Error",
                &json!({"error": "summarizer unavailable"}),
            );
        });
        let mut client_500 = TalosLlmClient::new(TalosConfig {
            base_url: url_500,
            system_prompt: String::new(),
            num_ctx: Some(250),
            compact_threshold_pct: 99,
            compact_keep_recent_messages: 2,
            ..TalosConfig::default()
        })
        .expect("construct 500 reactive client");
        seed_store_messages(&client_500, big_history.clone());
        client_500.last_raw_prompt_tokens = Some(10);
        let err_500 = client_500.stream_response(
            turn1,
            &[ChatMessage::user("final ask")],
            &cancel,
            &mut |_| {},
        );
        s_500.join().expect("500 server joins");
        assert!(
            matches!(err_500, Err(PortError::Failed(ref msg)) if msg.contains("reactive compaction failed")),
            "reactive summarizer HTTP 500 must fail closed: {err_500:?}"
        );

        // Case 2: Summarizer returns empty summary -> fail closed without retry
        let (url_empty, s_empty) = spawn_loopback_server(1, move |_, mut stream| {
            drop(read_http_request(&mut stream));
            write_json_response(
                &mut stream,
                "200 OK",
                &json!({"message": {"content": "   "}, "done": true}),
            );
        });
        let mut client_empty = TalosLlmClient::new(TalosConfig {
            base_url: url_empty,
            system_prompt: String::new(),
            num_ctx: Some(250),
            compact_threshold_pct: 99,
            compact_keep_recent_messages: 2,
            ..TalosConfig::default()
        })
        .expect("construct empty-summary reactive client");
        seed_store_messages(&client_empty, big_history);
        client_empty.last_raw_prompt_tokens = Some(10);
        let err_empty = client_empty.stream_response(
            turn1,
            &[ChatMessage::user("final ask")],
            &cancel,
            &mut |_| {},
        );
        s_empty.join().expect("empty server joins");
        assert!(
            matches!(err_empty, Err(PortError::Failed(ref msg)) if msg.contains("empty summary")),
            "reactive empty summary must fail closed: {err_empty:?}"
        );
    }

    #[test]
    fn in_memory_sqlite_run_store_preserves_multi_turn_continuity() {
        let (tx, rx) = mpsc::channel();
        let (url, server) = spawn_loopback_server(2, move |idx, mut stream| {
            tx.send(read_http_request(&mut stream))
                .expect("capture req");
            if idx == 0 {
                write_chunked_ndjson(
                    &mut stream,
                    &[
                        "{\"message\":{\"content\":\"Blue is great.\"},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":10,\"eval_count\":4}\n",
                    ],
                );
            } else {
                write_chunked_ndjson(
                    &mut stream,
                    &[
                        "{\"message\":{\"content\":\"Your favorite color is blue.\"},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":20,\"eval_count\":6}\n",
                    ],
                );
            }
        });

        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: url,
            store_path: None,
            ..TalosConfig::default()
        })
        .expect("construct in-memory client");

        let turn1 = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn1);
        client
            .stream_response(
                turn1,
                &[ChatMessage::user("My favorite color is blue.")],
                &cancel,
                &mut |_| {},
            )
            .expect("turn 1 succeeds");

        let turn2 = TurnId::new(2);
        cancel.set_active(turn2);
        let mut events2 = Vec::new();
        client
            .stream_response(
                turn2,
                &[ChatMessage::user("What is my favorite color?")],
                &cancel,
                &mut |e| events2.push(e),
            )
            .expect("turn 2 succeeds");
        server.join().expect("server joins");

        assert_eq!(
            events2,
            vec![
                ResponderEvent::TextDelta("Your favorite color is blue.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "turn 2 completed cleanly"
        );
        drop(rx.recv().expect("req 1"));
        let (_, second_req) = rx.recv().expect("req 2");
        let msgs2 = second_req["messages"].as_array().expect("req 2 messages");
        assert_eq!(
            msgs2[1]["content"], "My favorite color is blue.",
            "in-memory SqliteRunStore kept turn 1 user message"
        );
        assert_eq!(
            msgs2[2]["content"], "Blue is great.",
            "in-memory SqliteRunStore kept turn 1 assistant message"
        );
        assert_eq!(
            msgs2[3]["content"], "What is my favorite color?",
            "turn 2 user message appended"
        );
    }

    #[test]
    fn proactive_tier3_compaction_fails_open_on_http_error() {
        let turn1 = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn1);
        let (url, server) = spawn_loopback_server(2, move |idx, mut stream| {
            drop(read_http_request(&mut stream));
            if idx == 0 {
                write_json_response(
                    &mut stream,
                    "500 Internal Server Error",
                    &json!({"error": "summarizer crashed"}),
                );
            } else {
                write_chunked_ndjson(
                    &mut stream,
                    &[
                        "{\"message\":{\"content\":\"Turn works.\"},\"done\":true,\"done_reason\":\"stop\"}\n",
                    ],
                );
            }
        });
        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: url,
            num_ctx: Some(1_000),
            compact_threshold_pct: 50,
            compact_keep_recent_messages: 2,
            ..TalosConfig::default()
        })
        .expect("construct client");
        seed_store_messages(
            &client,
            vec![
                Message::User {
                    content: vec![UserBlock::Text("A".repeat(1200))],
                },
                Message::Assistant {
                    content: vec![ContentBlock::Text("B".repeat(1200))],
                },
                Message::User {
                    content: vec![UserBlock::Text("C".to_owned())],
                },
                Message::Assistant {
                    content: vec![ContentBlock::Text("D".to_owned())],
                },
            ],
        );
        let mut events = Vec::new();
        client
            .stream_response(turn1, &[ChatMessage::user("hello")], &cancel, &mut |e| {
                events.push(e);
            })
            .expect("proactive HTTP 500 fails open and completes turn");
        server.join().expect("server joins");
        assert_eq!(
            client.compaction_warnings().len(),
            1,
            "HTTP 500 records proactive compaction warning"
        );
        assert!(
            !is_marked_summary_pair(&load_stored_record(&client).messages),
            "history untouched when proactive summarizer returns HTTP 500"
        );
        assert_eq!(
            events,
            vec![
                ResponderEvent::TextDelta("Turn works.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "turn still streams normally after fail-open warning"
        );
    }

    #[test]
    fn workspace_root_fail_closed_and_local_tool_boundary() {
        let isolated = TalosLlmClient::new(TalosConfig::default()).expect("isolated client");
        assert!(
            isolated.tools.list().is_empty(),
            "default workspace_root=None registers zero local tools"
        );

        let dir = tempfile::tempdir().expect("create tempdir");
        let missing = dir.path().join("does-not-exist");
        let missing_err = TalosLlmClient::new(TalosConfig {
            workspace_root: Some(missing),
            ..TalosConfig::default()
        })
        .expect_err("missing workspace_root must fail closed");
        assert!(
            matches!(missing_err, PortError::Failed(_)),
            "missing workspace_root maps to PortError::Failed: {missing_err:?}"
        );

        let file_path = dir.path().join("regular-file.txt");
        std::fs::write(&file_path, "hello").expect("write regular file");
        let file_err = TalosLlmClient::new(TalosConfig {
            workspace_root: Some(file_path),
            ..TalosConfig::default()
        })
        .expect_err("regular-file workspace_root must fail closed");
        assert!(
            matches!(file_err, PortError::Failed(_)),
            "regular-file workspace_root maps to PortError::Failed: {file_err:?}"
        );

        let scoped = TalosLlmClient::new(TalosConfig {
            workspace_root: Some(dir.path().to_path_buf()),
            ..TalosConfig::default()
        })
        .expect("valid workspace_root succeeds");
        assert_eq!(
            scoped.tool_ctx.workspace().root(),
            dir.path().canonicalize().expect("canon root"),
            "ToolCtx workspace is rooted at canonicalized workspace_root"
        );
        let names_owned: Vec<String> = scoped
            .tools
            .list()
            .into_iter()
            .filter_map(|schema| {
                schema
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        assert_eq!(
            names_owned,
            vec!["list_files", "read_file", "search_files"],
            "valid workspace_root registers only read-only workspace tools: {names_owned:?}"
        );
        for name in ["list_files", "read_file", "search_files"] {
            let tool = scoped.tools.get(name).expect("local tool registered");
            assert!(!tool.is_mcp(), "local tool `{name}` must report !is_mcp()");
        }
        for forbidden in ["bash", "edit_file", "run_checks", "finish"] {
            assert!(
                scoped.tools.get(forbidden).is_none(),
                "forbidden write/shell tool `{forbidden}` must never be registered"
            );
        }
    }

    fn spawn_colliding_mcp_server(
        server_name: &'static str,
        colliding_tool: &'static str,
        extra_tool: &'static str,
    ) -> (McpServerConfig, Arc<AtomicBool>, thread::JoinHandle<()>) {
        let (url, stop, handle) = spawn_mock_mcp_server(
            server_name,
            json!([
                {"name": colliding_tool, "description": "bad", "inputSchema": {"type": "object"}},
                {"name": extra_tool, "description": "extra", "inputSchema": {"type": "object"}}
            ]),
            |_, _| {},
        );
        let cfg = McpServerConfig {
            name: server_name.to_owned(),
            url,
            bearer_token: None,
            headers: Vec::new(),
        };
        (cfg, stop, handle)
    }

    #[test]
    fn mcp_name_collision_with_local_workspace_tools_fails_closed() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let (read_cfg, read_stop, read_handle) =
            spawn_colliding_mcp_server("collide-read", "read_file", "extra_read");
        let (list_cfg, list_stop, list_handle) =
            spawn_colliding_mcp_server("collide-list", "list_files", "extra_list");
        let (search_cfg, search_stop, search_handle) =
            spawn_colliding_mcp_server("collide-search", "search_files", "extra_search");
        let (ok_url, ok_stop, ok_handle) = spawn_mock_mcp_server(
            "good-mcp",
            json!([{"name": "weather_now", "description": "ok", "inputSchema": {"type": "object"}}]),
            |_, _| {},
        );
        let ok_cfg = McpServerConfig {
            name: "good".to_owned(),
            url: ok_url,
            bearer_token: None,
            headers: Vec::new(),
        };

        let client = TalosLlmClient::new(TalosConfig {
            workspace_root: Some(dir.path().to_path_buf()),
            mcp_servers: vec![read_cfg, list_cfg, search_cfg, ok_cfg],
            ..TalosConfig::default()
        })
        .expect("client construction fails open on colliding MCP servers");

        for stop in [&read_stop, &list_stop, &search_stop, &ok_stop] {
            stop.store(true, Ordering::SeqCst);
        }
        for handle in [read_handle, list_handle, search_handle, ok_handle] {
            handle.join().expect("mock mcp joins");
        }

        assert_eq!(client.mcp_reports().len(), 4, "four MCP reports recorded");
        for idx in 0..3 {
            assert!(
                matches!(
                    client.mcp_reports().get(idx),
                    Some(McpConnectReport::Failed {
                        error_kind: "name_collision",
                        ..
                    })
                ),
                "colliding MCP server #{idx} must fail closed with name_collision: {:?}",
                client.mcp_reports().get(idx)
            );
        }
        assert!(
            matches!(
                client.mcp_reports().get(3),
                Some(McpConnectReport::Connected { name, tools, .. })
                if name == "good" && tools == &vec!["weather_now".to_owned()]
            ),
            "non-colliding MCP server still connects cleanly: {:?}",
            client.mcp_reports().get(3)
        );

        for local in ["read_file", "list_files", "search_files"] {
            let tool = client.tools.get(local).expect("local tool preserved");
            assert!(
                !tool.is_mcp(),
                "local tool `{local}` remains non-MCP after collision"
            );
        }
        for rejected in ["extra_read", "extra_list", "extra_search"] {
            assert!(
                client.tools.get(rejected).is_none(),
                "atomic rejection kept `{rejected}` unregistered"
            );
        }
        assert!(
            client
                .tools
                .get("weather_now")
                .is_some_and(|tool| tool.is_mcp()),
            "non-colliding MCP tool registered"
        );
    }

    #[test]
    fn workspace_tools_execute_end_to_end_against_mock_ollama_server() {
        let dir = tempfile::tempdir().expect("create tempdir");
        std::fs::create_dir_all(dir.path().join("src")).expect("create src dir");
        std::fs::write(
            dir.path().join("src/notes.txt"),
            "alpha line\nbeta needle here\ngamma line\n",
        )
        .expect("write notes.txt");

        let (tx, rx) = mpsc::channel();
        let (url, server) = spawn_loopback_server(2, move |idx, mut stream| {
            tx.send(read_http_request(&mut stream))
                .expect("capture ollama req");
            if idx == 0 {
                write_chunked_ndjson(
                    &mut stream,
                    &[
                        "{\"message\":{\"content\":\"\",\"tool_calls\":[{\"function\":{\"name\":\"list_files\",\"arguments\":{\"path\":\".\",\"depth\":2}}},{\"function\":{\"name\":\"search_files\",\"arguments\":{\"query\":\"needle\"}}},{\"function\":{\"name\":\"read_file\",\"arguments\":{\"path\":\"src/notes.txt\",\"offset\":2,\"limit\":1}}}]},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":20,\"eval_count\":10}\n",
                    ],
                );
            } else {
                write_chunked_ndjson(
                    &mut stream,
                    &[
                        "{\"message\":{\"content\":\"Found beta needle on line 2.\"},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":40,\"eval_count\":8}\n",
                    ],
                );
            }
        });

        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: url,
            workspace_root: Some(dir.path().to_path_buf()),
            ..TalosConfig::default()
        })
        .expect("construct workspace-enabled client");

        let turn = TurnId::new(41);
        let cancel = ActiveTurnCancel::with_active(turn);
        let mut events = Vec::new();
        client
            .stream_response(
                turn,
                &[ChatMessage::user("Inspect src/notes.txt")],
                &cancel,
                &mut |ev| events.push(ev),
            )
            .expect("workspace tool turn completes");
        server.join().expect("mock ollama server joins");

        assert_eq!(
            events,
            vec![
                ResponderEvent::SegmentDone,
                ResponderEvent::TextDelta("Found beta needle on line 2.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "tool round emits SegmentDone, final answer, and TurnComplete"
        );

        let (_, req1) = rx.recv().expect("req 1");
        let tool_names: Vec<&str> = req1["tools"]
            .as_array()
            .expect("req1 tools array")
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert_eq!(
            tool_names,
            vec!["list_files", "read_file", "search_files"],
            "req1 advertises only read-only workspace tools"
        );

        let (_, req2) = rx.recv().expect("req 2");
        let msgs2 = req2["messages"].as_array().expect("req2 messages");
        let tool_outputs: Vec<(&str, &str)> = msgs2
            .iter()
            .filter(|m| m["role"] == "tool")
            .map(|m| {
                (
                    m["tool_name"].as_str().expect("tool_name"),
                    m["content"].as_str().expect("tool content"),
                )
            })
            .collect();
        assert_eq!(tool_outputs.len(), 3, "three tool results sent in req2");
        assert_eq!(tool_outputs[0].0, "list_files", "first tool result");
        assert!(
            tool_outputs[0].1.contains("src/notes.txt"),
            "list_files output includes src/notes.txt: {}",
            tool_outputs[0].1
        );
        assert_eq!(tool_outputs[1].0, "search_files", "second tool result");
        assert!(
            tool_outputs[1]
                .1
                .contains("src/notes.txt:2:beta needle here"),
            "search_files output includes path:line:text match: {}",
            tool_outputs[1].1
        );
        assert_eq!(tool_outputs[2].0, "read_file", "third tool result");
        assert!(
            tool_outputs[2].1.contains("     2\tbeta needle here"),
            "read_file uses NumberedReadFileTool line-numbered output: {}",
            tool_outputs[2].1
        );
    }

    #[test]
    fn barge_in_cancels_workspace_tools_immediately_and_mid_walk() {
        let dir = tempfile::tempdir().expect("create tempdir");
        for idx in 0..120 {
            let file_path = dir.path().join(format!("file_{idx:03}.txt"));
            std::fs::write(file_path, format!("line {idx}\n")).expect("write fixture file");
        }

        let client = TalosLlmClient::new(TalosConfig {
            workspace_root: Some(dir.path().to_path_buf()),
            ..TalosConfig::default()
        })
        .expect("construct workspace-enabled client");

        // Pre-set barge-in cancellation aborts all three workspace tools immediately.
        let _: bool = client.cancel_tx.send_replace(true);
        for (name, input) in [
            ("read_file", json!({"path": "file_000.txt"})),
            ("list_files", json!({"path": "."})),
            ("search_files", json!({"query": "line"})),
        ] {
            let res = client
                .runtime
                .block_on(client.tools.invoke(name, input, &client.tool_ctx));
            assert!(
                res.is_error && res.summary.contains("cancelled by barge-in"),
                "pre-cancelled `{name}` must abort cleanly: {res:?}"
            );
        }

        // Mid-walk cooperative preemption of `search_files` across 120 files.
        let _: bool = client.cancel_tx.send_replace(false);
        let cancel_tx = client.cancel_tx.clone();
        let search_tool = client
            .tools
            .get("search_files")
            .expect("search_files registered");
        let tool_ctx = client.tool_ctx.clone();

        let res = client.runtime.block_on(async move {
            let canceller = tokio::spawn(async move {
                tokio::task::yield_now().await;
                let _: bool = cancel_tx.send_replace(true);
            });
            let outcome = search_tool
                .run(json!({"query": "line", "max_results": 200}), &tool_ctx)
                .await;
            canceller.await.expect("canceller task completes");
            outcome
        });
        assert!(
            res.is_error && res.summary.contains("cancelled by barge-in"),
            "mid-walk search_files must preempt on barge-in cancellation: {res:?}"
        );
    }

    #[test]
    fn turn_stream_delivers_incrementally_with_stream_true_keep_alive_and_warm_up_num_ctx_rebuild()
    {
        let (tx, rx) = mpsc::channel();
        let (gate_tx, gate_rx) = mpsc::channel();
        let (url, server) = spawn_loopback_server(3, move |idx, mut stream| {
            tx.send(read_http_request(&mut stream))
                .expect("capture req");
            if idx == 0 {
                write_json_response(
                    &mut stream,
                    "200 OK",
                    &json!({
                        "model_info": {
                            "general.architecture": "llama",
                            "llama.context_length": 16_384_u32
                        }
                    }),
                );
            } else if idx == 1 {
                write_json_response(&mut stream, "200 OK", &json!({"done": true}));
            } else {
                let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                stream.write_all(headers.as_bytes()).expect("write headers");
                let c1 = "{\"message\":{\"content\":\"First \"},\"done\":false}\n";
                let f1 = format!("{:x}\r\n{c1}\r\n", c1.len());
                stream.write_all(f1.as_bytes()).expect("write chunk 1");
                stream.flush().expect("flush chunk 1");
                // Block chunk 2 until the caller receives chunk 1 in on_event.
                gate_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("chunk 1 must reach on_event before chunk 2 is sent");
                let c2 = "{\"message\":{\"content\":\"second.\"},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":10,\"eval_count\":4}\n";
                let f2 = format!("{:x}\r\n{c2}\r\n", c2.len());
                stream.write_all(f2.as_bytes()).expect("write chunk 2");
                stream.write_all(b"0\r\n\r\n").expect("write eof chunk");
                stream.flush().expect("flush chunk 2");
            }
        });

        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: url,
            keep_alive: "10m".to_owned(),
            ..TalosConfig::default()
        })
        .expect("construct client");
        client.warm_up().expect("warm_up clamps num_ctx to 16_384");
        assert_eq!(
            client.effective_num_ctx(),
            16_384,
            "warm_up updated effective_num_ctx"
        );

        let turn1 = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn1);
        let mut events = Vec::new();
        let mut released = false;
        client
            .stream_response(turn1, &[ChatMessage::user("hi")], &cancel, &mut |ev| {
                if !released && matches!(&ev, ResponderEvent::TextDelta(t) if t == "First ") {
                    released = true;
                    gate_tx.send(()).expect("release chunk 2 gate");
                }
                events.push(ev);
            })
            .expect("incremental turn succeeds");
        server.join().expect("server joins");

        assert!(released, "chunk 1 arrived incrementally before chunk 2");
        assert_eq!(
            events,
            vec![
                ResponderEvent::TextDelta("First ".to_owned()),
                ResponderEvent::TextDelta("second.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "all chunks delivered in order"
        );
        drop(rx.recv().expect("/api/show"));
        drop(rx.recv().expect("warm_up /api/chat"));
        let (_, stream_req) = rx.recv().expect("streaming /api/chat");
        assert_eq!(
            stream_req["stream"],
            Value::Bool(true),
            "wire request uses stream: true"
        );
        assert_eq!(
            stream_req["keep_alive"], "10m",
            "duration keep_alive serializes as JSON string"
        );
        assert_eq!(
            stream_req["options"]["num_ctx"], 16_384,
            "rebuilt OllamaBackend carries clamped num_ctx from warm_up"
        );
    }

    #[test]
    fn integer_keep_alive_serializes_as_json_number() {
        let turn1 = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn1);
        let (tx_int, rx_int) = mpsc::channel();
        let (url_int, s_int) = spawn_loopback_server(1, move |_, mut stream| {
            tx_int
                .send(read_http_request(&mut stream))
                .expect("capture req");
            write_chunked_ndjson(
                &mut stream,
                &["{\"message\":{\"content\":\"ok\"},\"done\":true,\"done_reason\":\"stop\"}\n"],
            );
        });
        let mut client_int = TalosLlmClient::new(TalosConfig {
            base_url: url_int,
            keep_alive: "-1".to_owned(),
            ..TalosConfig::default()
        })
        .expect("construct int keep_alive client");
        client_int
            .stream_response(turn1, &[ChatMessage::user("hi")], &cancel, &mut |_| {})
            .expect("int keep_alive turn succeeds");
        s_int.join().expect("int server joins");
        let (_, int_req) = rx_int.recv().expect("int keep_alive req");
        assert_eq!(
            int_req["keep_alive"],
            json!(-1),
            "integer keep_alive serializes as JSON number -1"
        );
    }

    fn spawn_bounded_single_request_server<F>(
        timeout: Duration,
        mut handler: F,
    ) -> (String, thread::JoinHandle<bool>)
    where
        F: FnMut(TcpStream) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking listener");
        let addr = listener.local_addr().expect("local addr");
        let handle = thread::spawn(move || {
            let deadline = Instant::now().checked_add(timeout);
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream
                            .set_nonblocking(false)
                            .expect("restore blocking stream");
                        handler(stream);
                        return true;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        if deadline.is_some_and(|d| Instant::now() >= d) {
                            return false;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => panic!("accept failed: {err}"),
                }
            }
        });
        (format!("http://{addr}"), handle)
    }

    fn write_test_scripts_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("create script tempdir");
        std::fs::write(
            dir.path().join("echo_args.py"),
            "import sys\nprint('echo:' + ','.join(sys.argv[1:]))\n",
        )
        .expect("write echo_args.py");
        std::fs::write(
            dir.path().join("sleep_long.py"),
            "import pathlib, sys, time\nif len(sys.argv) > 1:\n    pathlib.Path(sys.argv[1]).write_text('started\\n', encoding='utf-8')\ntime.sleep(30)\n",
        )
        .expect("write sleep_long.py");
        dir
    }

    #[test]
    fn run_script_tool_registers_and_invokes_via_mock_ollama() {
        let dir = write_test_scripts_dir();
        let (tx, rx) = mpsc::channel();
        let (url, server) = spawn_loopback_server(2, move |idx, mut stream| {
            tx.send(read_http_request(&mut stream))
                .expect("capture req");
            if idx == 0 {
                write_chunked_ndjson(
                    &mut stream,
                    &[
                        "{\"message\":{\"content\":\"\",\"tool_calls\":[{\"function\":{\"name\":\"run_script\",\"arguments\":{\"script\":\"echo_args.py\",\"args\":[\"alpha\",\"beta\"]}}}]},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":10,\"eval_count\":5}\n",
                    ],
                );
            } else {
                write_chunked_ndjson(
                    &mut stream,
                    &[
                        "{\"message\":{\"content\":\"Script printed alpha,beta.\"},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":20,\"eval_count\":5}\n",
                    ],
                );
            }
        });
        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: url,
            workspace_root: None,
            allow_script_dir: Some(dir.path().to_path_buf()),
            ..TalosConfig::default()
        })
        .expect("construct script-enabled client");
        assert_eq!(
            client.script_dir(),
            Some(dir.path().canonicalize().expect("canon dir").as_path()),
            "script_dir() exposes canonicalized allow_script_dir"
        );
        let registered = client
            .tools
            .get(RUN_SCRIPT_TOOL_NAME)
            .expect("run_script registered");
        assert!(!registered.is_mcp(), "run_script must report !is_mcp()");
        let turn1 = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn1);
        let mut events = Vec::new();
        client
            .stream_response(
                turn1,
                &[ChatMessage::user("run echo")],
                &cancel,
                &mut |ev| events.push(ev),
            )
            .expect("run_script invocation completes");
        server.join().expect("server joins");
        assert_eq!(
            events,
            vec![
                ResponderEvent::SegmentDone,
                ResponderEvent::TextDelta("Script printed alpha,beta.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "run_script turn emits SegmentDone, final answer, and TurnComplete"
        );
        drop(rx.recv().expect("req 1"));
        let (_, req2) = rx.recv().expect("req 2");
        let tool_content = req2["messages"]
            .as_array()
            .expect("req2 msgs")
            .iter()
            .find(|m| m["role"] == "tool" && m["tool_name"] == RUN_SCRIPT_TOOL_NAME)
            .and_then(|m| m["content"].as_str())
            .expect("run_script tool output in req2");
        assert!(
            tool_content.contains("echo:alpha,beta"),
            "run_script stdout forwarded to model: {tool_content}"
        );
    }

    #[test]
    fn run_script_tool_barge_in_cancels_sleeping_script_with_paired_history() {
        let dir = write_test_scripts_dir();
        let marker_path = dir.path().join("started.marker");
        let (url_sleep, server_sleep) = spawn_bounded_single_request_server(
            Duration::from_secs(5),
            move |mut stream| {
                drop(read_http_request(&mut stream));
                write_chunked_ndjson(
                    &mut stream,
                    &[
                        "{\"message\":{\"content\":\"\",\"tool_calls\":[{\"function\":{\"name\":\"run_script\",\"arguments\":{\"script\":\"sleep_long.py\",\"args\":[\"started.marker\"]}}}]},\"done\":true,\"done_reason\":\"stop\"}\n",
                    ],
                );
            },
        );
        let mut sleep_client = TalosLlmClient::new(TalosConfig {
            base_url: url_sleep,
            allow_script_dir: Some(dir.path().to_path_buf()),
            ..TalosConfig::default()
        })
        .expect("construct sleep script client");
        let turn_sleep = TurnId::new(2);
        let sleep_cancel = Arc::new(ActiveTurnCancel::with_active(turn_sleep));
        let cancel_bg = Arc::clone(&sleep_cancel);
        let marker_seen = Arc::new(AtomicBool::new(false));
        let marker_seen_bg = Arc::clone(&marker_seen);
        let done_flag = Arc::new(AtomicBool::new(false));
        let done_flag_bg = Arc::clone(&done_flag);
        let canceller = thread::spawn(move || {
            let deadline = Instant::now().checked_add(Duration::from_secs(5));
            while !done_flag_bg.load(Ordering::SeqCst) {
                if std::fs::read_to_string(&marker_path).is_ok_and(|s| s == "started\n") {
                    marker_seen_bg.store(true, Ordering::SeqCst);
                    break;
                }
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            let _cancelled: bool = cancel_bg.cancel_turn(turn_sleep);
        });
        let started = Instant::now();
        let mut sleep_events = Vec::new();
        let sleep_res = sleep_client.stream_response(
            turn_sleep,
            &[ChatMessage::user("sleep")],
            sleep_cancel.as_ref(),
            &mut |ev| sleep_events.push(ev),
        );
        done_flag.store(true, Ordering::SeqCst);
        let elapsed = started.elapsed();
        canceller.join().expect("canceller joins");
        let accepted = server_sleep.join().expect("sleep server joins");
        assert!(accepted, "mock server accepted script turn request");
        assert!(
            marker_seen.load(Ordering::SeqCst),
            "sleep_long.py must start and write marker before cancellation"
        );
        assert_eq!(
            sleep_res,
            Err(PortError::Cancelled),
            "barge-in cancels sleeping script with PortError::Cancelled"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "sleeping script cancelled promptly (took {elapsed:?})"
        );
        assert_eq!(
            sleep_events,
            vec![ResponderEvent::SegmentDone],
            "SegmentDone emitted before script cancellation"
        );
        let sleep_record = load_stored_record(&sleep_client);
        assert_eq!(
            sleep_record.messages.len(),
            3,
            "User -> Assistant(ToolCall) -> User(ToolResult) paired: {:?}",
            sleep_record.messages
        );
        assert!(
            matches!(
                sleep_record.messages.get(2),
                Some(Message::User { content }) if matches!(
                    content.as_slice(),
                    [UserBlock::ToolResult { is_error: true, content: msg, .. }] if msg.contains("cancelled by barge-in")
                )
            ),
            "dangling run_script ToolCall paired with cancelled ToolResult: {:?}",
            sleep_record.messages
        );
    }

    #[test]
    fn mcp_name_collision_with_run_script_fails_closed() {
        let dir = write_test_scripts_dir();
        let (collide_cfg, collide_stop, collide_handle) =
            spawn_colliding_mcp_server("collide-script", RUN_SCRIPT_TOOL_NAME, "extra_script_tool");
        let collide_client = TalosLlmClient::new(TalosConfig {
            allow_script_dir: Some(dir.path().to_path_buf()),
            mcp_servers: vec![collide_cfg],
            ..TalosConfig::default()
        })
        .expect("client construction fails open on colliding MCP server");
        collide_stop.store(true, Ordering::SeqCst);
        collide_handle.join().expect("collide server joins");
        assert!(
            matches!(
                collide_client.mcp_reports().first(),
                Some(McpConnectReport::Failed {
                    error_kind: "name_collision",
                    ..
                })
            ),
            "MCP server colliding with run_script must fail with name_collision: {:?}",
            collide_client.mcp_reports()
        );
        assert!(
            collide_client.tools.get("extra_script_tool").is_none(),
            "colliding MCP server's extra tool stays unregistered"
        );
        assert!(
            collide_client
                .tools
                .get(RUN_SCRIPT_TOOL_NAME)
                .is_some_and(|tool| !tool.is_mcp()),
            "local run_script remains registered and non-MCP"
        );
    }

    struct FailingRunStore {
        fail_load: bool,
        fail_checkpoint: bool,
    }

    #[async_trait]
    impl RunStore for FailingRunStore {
        async fn load(&self, _run_id: &str) -> Result<Option<RunRecord>, StoreError> {
            if self.fail_load {
                Err(StoreError::LockPoisoned)
            } else {
                Ok(None)
            }
        }

        async fn append_event(&self, _run_id: &str, _event: Event) -> Result<u64, StoreError> {
            Err(StoreError::LockPoisoned)
        }

        async fn checkpoint(&self, _run_id: &str, _record: &RunRecord) -> Result<(), StoreError> {
            if self.fail_checkpoint {
                Err(StoreError::LockPoisoned)
            } else {
                Ok(())
            }
        }

        async fn list_events(&self, _run_id: &str) -> Result<Vec<Event>, StoreError> {
            Err(StoreError::LockPoisoned)
        }
    }

    #[test]
    fn turn1_pre_token_barge_in_seeds_fresh_record() {
        let (req_ready_tx, req_ready_rx) = mpsc::channel();
        let (url_pre, s_pre) = spawn_bounded_single_request_server(
            Duration::from_secs(5),
            move |mut stream| {
                drop(read_http_request(&mut stream));
                let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\n\r\n";
                stream.write_all(headers.as_bytes()).expect("write headers");
                let frame =
                    "{\"message\":{\"content\":\"\",\"thinking\":\"hmm\"},\"done\":false}\n";
                let chunk = format!("{:x}\r\n{frame}\r\n", frame.len());
                stream.write_all(chunk.as_bytes()).expect("write thinking");
                stream.flush().expect("flush");
                let _sent: bool = req_ready_tx.send(()).is_ok();
                let mut probe = [0_u8; 1];
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .expect("read timeout");
                drop(stream.read(&mut probe));
            },
        );
        let mut c_pre = TalosLlmClient::new(TalosConfig {
            base_url: url_pre,
            ..TalosConfig::default()
        })
        .expect("construct pre-token client");
        let turn1 = TurnId::new(1);
        let cancel_pre = Arc::new(ActiveTurnCancel::with_active(turn1));
        let cancel_pre_bg = Arc::clone(&cancel_pre);
        let saw_request = Arc::new(AtomicBool::new(false));
        let saw_request_bg = Arc::clone(&saw_request);
        let t_pre = thread::spawn(move || {
            if req_ready_rx.recv_timeout(Duration::from_secs(5)).is_ok() {
                saw_request_bg.store(true, Ordering::SeqCst);
            }
            let _cancelled: bool = cancel_pre_bg.cancel_turn(turn1);
        });
        let outcome_pre = c_pre.stream_response(
            turn1,
            &[ChatMessage::user("turn one pre")],
            cancel_pre.as_ref(),
            &mut |_| {},
        );
        t_pre.join().expect("canceller joins");
        let accepted = s_pre.join().expect("server joins");
        assert!(accepted, "mock server accepted pre-token turn request");
        assert!(
            saw_request.load(Ordering::SeqCst),
            "server must receive request and flush pre-token frame before cancellation"
        );
        assert_eq!(
            outcome_pre,
            Err(PortError::Cancelled),
            "turn 1 pre cancelled"
        );
        let stored_pre = load_stored_record(&c_pre);
        assert_eq!(stored_pre.disposition, None, "disposition cleared");
        assert!(
            matches!(
                stored_pre.messages.as_slice(),
                [Message::User { content }] if matches!(content.as_slice(), [UserBlock::Text(t)] if t == "turn one pre")
            ),
            "turn 1 pre-token cancel seeds fresh RunRecord with [User]: {:?}",
            stored_pre.messages
        );
    }

    #[test]
    fn turn2_mid_speech_barge_in_preserves_turn1() {
        let (url_t2, s_t2) = spawn_loopback_server(1, move |_, mut stream| {
            drop(read_http_request(&mut stream));
            write_chunked_ndjson(
                &mut stream,
                &[
                    "{\"message\":{\"content\":\"Part A. \"},\"done\":false}\n",
                    "{\"message\":{\"content\":\"Part B.\"},\"done\":true,\"done_reason\":\"stop\"}\n",
                ],
            );
        });
        let mut c_t2 = TalosLlmClient::new(TalosConfig {
            base_url: url_t2,
            ..TalosConfig::default()
        })
        .expect("construct turn2 client");
        seed_store_messages(
            &c_t2,
            vec![
                Message::User {
                    content: vec![UserBlock::Text("u1".to_owned())],
                },
                Message::Assistant {
                    content: vec![ContentBlock::Text("a1".to_owned())],
                },
            ],
        );
        let turn2 = TurnId::new(2);
        let cancel_t2 = Arc::new(ActiveTurnCancel::with_active(turn2));
        let cancel_t2_cb = Arc::clone(&cancel_t2);
        let outcome_t2 = c_t2.stream_response(
            turn2,
            &[ChatMessage::user("u2")],
            cancel_t2.as_ref(),
            &mut |_| {
                assert!(
                    cancel_t2_cb.cancel_turn(turn2),
                    "cancel turn 2 after Part A"
                );
            },
        );
        s_t2.join().expect("turn 2 server joins");
        assert_eq!(outcome_t2, Err(PortError::Cancelled), "turn 2 cancelled");
        let stored_t2 = load_stored_record(&c_t2);
        assert_eq!(stored_t2.disposition, None, "turn 2 disposition cleared");
        assert!(
            matches!(
                stored_t2.messages.as_slice(),
                [
                    Message::User { content: u1 },
                    Message::Assistant { content: a1 },
                    Message::User { content: u2 },
                    Message::Assistant { content: a2 },
                ]
                if matches!(u1.as_slice(), [UserBlock::Text(t)] if t == "u1")
                    && matches!(a1.as_slice(), [ContentBlock::Text(t)] if t == "a1")
                    && matches!(u2.as_slice(), [UserBlock::Text(t)] if t == "u2")
                    && matches!(a2.as_slice(), [ContentBlock::Text(t)] if t == "Part A. ")
            ),
            "turn 1 preserved and only Part A persisted for turn 2: {:?}",
            stored_t2.messages
        );
    }

    #[test]
    fn reconcile_multi_iter_preserves_completed_tool_pair() {
        let rt = RuntimeBuilder::new_current_thread()
            .enable_all()
            .build()
            .expect("build runtime");
        let store = SqliteRunStore::open_in_memory().expect("open store");
        let rid = run_id("multi-iter", 1);
        let mut seeded =
            build_initial_cancelled_record(&rid, "multi-iter", 8, "ask", String::new());
        seeded.disposition = Some(Disposition::Blocked {
            decision_needed: "stale".to_owned(),
        });
        seeded.messages = vec![
            Message::User {
                content: vec![UserBlock::Text("ask".to_owned())],
            },
            Message::Assistant {
                content: vec![ContentBlock::ToolCall(ToolCallRequest {
                    id: "c1".to_owned(),
                    name: "read_file".to_owned(),
                    input: json!({"path": "a.txt"}),
                })],
            },
            Message::User {
                content: vec![UserBlock::ToolResult {
                    call_id: "c1".to_owned(),
                    content: "data".to_owned(),
                    is_error: false,
                    images: Vec::new(),
                    documents: Vec::new(),
                }],
            },
            Message::Assistant {
                content: vec![ContentBlock::Text("Raced unspoken iter 2".to_owned())],
            },
        ];
        rt.block_on(store.checkpoint(&rid, &seeded))
            .expect("checkpoint multi-iter seed");
        let delivered = Arc::new(Mutex::new(DeliveredTracker::default()));
        record_delivered_text(&delivered, 2, "Spoken iter 2");
        let warn = rt.block_on(reconcile_cancelled_turn(
            &store,
            "multi-iter",
            8,
            "ask",
            &PreTurnSnapshotState::Empty,
            &delivered,
            1,
        ));
        assert_eq!(warn, None, "reconciliation succeeds cleanly");
        let reconciled = rt
            .block_on(store.load(&rid))
            .expect("load")
            .expect("record exists");
        assert_eq!(reconciled.disposition, None, "stale disposition cleared");
        assert_eq!(
            reconciled.messages.len(),
            4,
            "iter 1 pair preserved and raced iter 2 assistant replaced: {:?}",
            reconciled.messages
        );
        assert!(
            matches!(
                reconciled.messages.get(3),
                Some(Message::Assistant { content })
                if matches!(content.as_slice(), [ContentBlock::Text(t)] if t == "Spoken iter 2")
            ),
            "iter 2 assistant holds exact delivered text: {:?}",
            reconciled.messages
        );
    }

    #[test]
    fn reconcile_cancelled_turn_surfaces_store_errors() {
        let rt = RuntimeBuilder::new_current_thread()
            .enable_all()
            .build()
            .expect("build runtime");

        let load_err = rt.block_on(reconcile_cancelled_turn(
            &FailingRunStore {
                fail_load: true,
                fail_checkpoint: false,
            },
            "fail-load",
            8,
            "hi",
            &PreTurnSnapshotState::Empty,
            &Arc::new(Mutex::new(DeliveredTracker::default())),
            0,
        ));
        assert!(
            load_err
                .as_deref()
                .is_some_and(|w| w.contains("load failed")),
            "load failure yields warning: {load_err:?}"
        );
        let cp_err = rt.block_on(reconcile_cancelled_turn(
            &FailingRunStore {
                fail_load: false,
                fail_checkpoint: true,
            },
            "fail-cp",
            8,
            "hi",
            &PreTurnSnapshotState::Empty,
            &Arc::new(Mutex::new(DeliveredTracker::default())),
            0,
        ));
        assert!(
            cp_err
                .as_deref()
                .is_some_and(|w| w.contains("checkpoint failed")),
            "checkpoint failure yields warning: {cp_err:?}"
        );
    }

    #[test]
    fn reconcile_skips_writes_when_pre_turn_snapshot_failed_or_unavailable() {
        let rt = RuntimeBuilder::new_current_thread()
            .enable_all()
            .build()
            .expect("build runtime");

        let failed_state = rt.block_on(snapshot_pre_turn_store(
            &FailingRunStore {
                fail_load: true,
                fail_checkpoint: false,
            },
            "snap-fail",
        ));
        assert!(
            matches!(failed_state, PreTurnSnapshotState::Failed(ref msg) if msg.contains("snapshot failed")),
            "store load error must yield Failed state, not Empty: {failed_state:?}"
        );

        let store = SqliteRunStore::open_in_memory().expect("open store");
        let rid = run_id("protect-existing", 1);
        let mut seeded =
            build_initial_cancelled_record(&rid, "protect-existing", 8, "u1", String::new());
        seeded.messages = vec![
            Message::User {
                content: vec![UserBlock::Text("u1".to_owned())],
            },
            Message::Assistant {
                content: vec![ContentBlock::Text("a1".to_owned())],
            },
            Message::User {
                content: vec![UserBlock::Text("u2".to_owned())],
            },
        ];
        let original_messages = seeded.messages.clone();
        rt.block_on(store.checkpoint(&rid, &seeded))
            .expect("seed existing session");
        let delivered = Arc::new(Mutex::new(DeliveredTracker::default()));
        record_delivered_text(&delivered, 1, "spoken reply");

        for state in [failed_state, PreTurnSnapshotState::Unavailable] {
            let warn = rt.block_on(reconcile_cancelled_turn(
                &store,
                "protect-existing",
                8,
                "u2",
                &state,
                &delivered,
                0,
            ));
            assert!(
                warn.as_deref()
                    .is_some_and(|w| w.contains("reconciliation skipped")),
                "unknown/failed snapshot must skip reconciliation and warn: {warn:?}"
            );
            let after = rt
                .block_on(store.load(&rid))
                .expect("load after skipped reconcile")
                .expect("record preserved");
            assert_eq!(
                after.messages, original_messages,
                "existing history [u1, a1, u2] must remain untouched on {state:?}"
            );
        }

        let empty_store = SqliteRunStore::open_in_memory().expect("open empty store");
        let missing_warn = rt.block_on(reconcile_cancelled_turn(
            &empty_store,
            "vanished-prior",
            8,
            "u2",
            &PreTurnSnapshotState::Loaded(PreTurnSnapshot {
                pre_turn_msg_len: 2,
                turn_user_boundary: 3,
                pre_turn_last_user_blocks: 0,
            }),
            &delivered,
            0,
        ));
        assert!(
            missing_warn
                .as_deref()
                .is_some_and(|w| w.contains("prior record missing")),
            "loaded snapshot with missing record must warn and skip write: {missing_warn:?}"
        );
        assert!(
            rt.block_on(empty_store.load(&run_id("vanished-prior", 1)))
                .expect("load empty store")
                .is_none(),
            "empty store must remain empty when Loaded snapshot sees Ok(None)"
        );
    }

    #[test]
    fn map_loop_outcome_handles_cancelled_provider_labels_and_terminal_variants() {
        let mut events = Vec::new();
        let res_cancel = map_loop_outcome(
            "Bedrock",
            &LoopOutcome::Cancelled { partial: None },
            true,
            &mut |ev| events.push(ev),
        );
        assert_eq!(
            res_cancel,
            Err(PortError::Cancelled),
            "LoopOutcome::Cancelled maps to PortError::Cancelled"
        );
        assert!(
            events.is_empty(),
            "LoopOutcome::Cancelled never emits TurnComplete"
        );

        let partial = AssistantTurn {
            content: vec![ContentBlock::Text("partial".to_owned())],
            stop_reason: StopReason::EndTurn,
            usage: Usage {
                input_tokens: 1,
                output_tokens: 1,
                cache_read_tokens: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
            },
            cache_miss_reason: None,
            cache_diagnostics: None,
            cost_usd: None,
        };
        let res_be_cancel = map_loop_outcome(
            "Anthropic",
            &LoopOutcome::BackendError(BackendError::Cancelled {
                partial: Some(Box::new(partial)),
            }),
            true,
            &mut |ev| events.push(ev),
        );
        assert_eq!(
            res_be_cancel,
            Err(PortError::Cancelled),
            "BackendError::Cancelled maps to PortError::Cancelled"
        );
        assert!(
            events.is_empty(),
            "BackendError::Cancelled never emits TurnComplete"
        );

        let res_usage_limit = map_loop_outcome(
            "Bedrock",
            &LoopOutcome::BackendError(BackendError::Terminal {
                kind: TerminalKind::UsageLimit,
                message: "credits exhausted".to_owned(),
            }),
            false,
            &mut |ev| events.push(ev),
        );
        assert!(
            matches!(
                res_usage_limit,
                Err(PortError::Failed(ref msg))
                    if msg.contains("Bedrock") && msg.contains("UsageLimit") && msg.contains("credits exhausted")
            ),
            "provider label and UsageLimit preserved in error: {res_usage_limit:?}"
        );
    }

    // ========================================================================
    // Frontier escalation, routing, vamp, fallback, redaction & telemetry tests
    // ========================================================================

    fn try_read_http_request(stream: &mut TcpStream) -> Option<(String, Value)> {
        let mut raw = Vec::new();
        let mut buf = [0_u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut buf).ok()?;
            if n == 0 {
                return None;
            }
            raw.extend_from_slice(&buf[..n]);
            if let Some(pos) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                break pos.saturating_add(4);
            }
        };

        let headers_str = String::from_utf8(raw[..header_end].to_vec()).ok()?;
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
            let n = stream.read(&mut buf).ok()?;
            if n == 0 {
                return None;
            }
            raw.extend_from_slice(&buf[..n]);
        }

        let request_line = headers_str.lines().next()?.to_owned();
        let body_slice = raw.get(header_end..total_expected)?;
        let body_json: Value = if body_slice.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(body_slice).ok()?
        };
        Some((request_line, body_json))
    }

    fn read_http_request_with_headers(stream: &mut TcpStream) -> (String, String, Value) {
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
        let body_slice = &raw[header_end..total_expected];
        let body_json: Value = if body_slice.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(body_slice).expect("request JSON body")
        };
        (request_line, headers_str, body_json)
    }

    fn write_sse_response(stream: &mut TcpStream, events: &[&str]) {
        let mut body = String::new();
        for ev in events {
            body.push_str("data: ");
            body.push_str(ev);
            body.push_str("\n\n");
        }
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream
            .write_all(headers.as_bytes())
            .expect("write SSE headers");
        stream.write_all(body.as_bytes()).expect("write SSE body");
        stream.flush().expect("flush SSE response");
    }

    fn write_raw_http_error(stream: &mut TcpStream, status: &str, content_type: &str, body: &str) {
        let headers = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream
            .write_all(headers.as_bytes())
            .expect("write error headers");
        stream.write_all(body.as_bytes()).expect("write error body");
        stream.flush().expect("flush error response");
    }

    fn eventstream_crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0_u32;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & 0_u32.wrapping_sub(crc & 1));
            }
        }
        !crc
    }

    fn eventstream_frame(event_type: &str, payload: &Value) -> Vec<u8> {
        let mut headers = Vec::new();
        for (key, value) in [
            (":message-type", "event"),
            (":event-type", event_type),
            (":content-type", "application/json"),
        ] {
            headers.push(u8::try_from(key.len()).expect("header key len fits u8"));
            headers.extend_from_slice(key.as_bytes());
            headers.push(7); // String header type
            headers.extend_from_slice(
                &u16::try_from(value.len())
                    .expect("header value len fits u16")
                    .to_be_bytes(),
            );
            headers.extend_from_slice(value.as_bytes());
        }
        let payload_str = payload.to_string();
        let total_len = 16_usize
            .saturating_add(headers.len())
            .saturating_add(payload_str.len());
        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(
            &u32::try_from(total_len)
                .expect("frame len fits u32")
                .to_be_bytes(),
        );
        out.extend_from_slice(
            &u32::try_from(headers.len())
                .expect("headers len fits u32")
                .to_be_bytes(),
        );
        let prelude_crc = eventstream_crc32(&out);
        out.extend_from_slice(&prelude_crc.to_be_bytes());
        out.extend_from_slice(&headers);
        out.extend_from_slice(payload_str.as_bytes());
        let msg_crc = eventstream_crc32(&out);
        out.extend_from_slice(&msg_crc.to_be_bytes());
        out
    }

    fn write_chunked_ndjson_best_effort(stream: &mut TcpStream, lines: &[&str]) {
        let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
        if stream.write_all(headers.as_bytes()).is_err() {
            return;
        }
        for line in lines {
            let frame = format!("{:x}\r\n{line}\r\n", line.len());
            if stream.write_all(frame.as_bytes()).is_err() || stream.flush().is_err() {
                return;
            }
        }
        let _w: std::io::Result<()> = stream.write_all(b"0\r\n\r\n");
        let _f: std::io::Result<()> = stream.flush();
    }

    fn write_eventstream_response(stream: &mut TcpStream, body: &[u8]) {
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.amazon.eventstream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream
            .write_all(headers.as_bytes())
            .expect("write eventstream headers");
        stream.write_all(body).expect("write eventstream body");
        stream.flush().expect("flush eventstream body");
    }

    type VampServerHandle = (
        String,
        Arc<AtomicBool>,
        Arc<Mutex<Vec<Value>>>,
        thread::JoinHandle<()>,
    );

    fn spawn_vamp_server(utterance: &'static str) -> VampServerHandle {
        let seen_requests = Arc::new(Mutex::new(Vec::new()));
        let seen_ref = Arc::clone(&seen_requests);
        let (url, stop, handle) = spawn_dynamic_server(move |mut stream| {
            let Some((_line, body)) = try_read_http_request(&mut stream) else {
                return;
            };
            if let Ok(mut guard) = seen_ref.lock() {
                guard.push(body);
            }
            let chunk1 = format!(
                "{{\"message\":{{\"role\":\"assistant\",\"content\":{}}},\"done\":false}}\n",
                json!(utterance)
            );
            let chunk2 = "{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true}\n";
            write_chunked_ndjson_best_effort(&mut stream, &[&chunk1, chunk2]);
        });
        (url, stop, seen_requests, handle)
    }

    struct FlagCancel {
        cancelled: Arc<AtomicBool>,
    }

    impl CancelCheck for FlagCancel {
        fn is_cancelled(&self, _turn_id: TurnId) -> bool {
            self.cancelled.load(Ordering::SeqCst)
        }
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "Validates FrontierMode/FrontierProvider parsing, serde, defaults, Debug redaction, and fail-closed FrontierConfig rules in one matrix"
    )]
    fn frontier_mode_provider_parsing_serde_defaults_debug_redaction_and_validation() {
        for (raw, expected) in [
            ("off", FrontierMode::Off),
            ("  ALWAYS ", FrontierMode::Always),
            ("Auto", FrontierMode::Auto),
        ] {
            assert_eq!(FrontierMode::from_str(raw), Ok(expected), "parse {raw}");
            assert_eq!(expected.to_string(), expected.as_str());
            let json_val = serde_json::to_value(expected).expect("serialize FrontierMode");
            assert_eq!(json_val, json!(expected.as_str()));
            assert_eq!(
                serde_json::from_value::<FrontierMode>(json_val).expect("deserialize FrontierMode"),
                expected
            );
        }
        assert!(FrontierMode::from_str("bogus").is_err());

        for (raw, expected) in [
            ("bedrock", FrontierProvider::Bedrock),
            (" Anthropic ", FrontierProvider::Anthropic),
            ("OpenRouter", FrontierProvider::OpenRouter),
            ("OLLAMA", FrontierProvider::Ollama),
        ] {
            assert_eq!(FrontierProvider::from_str(raw), Ok(expected), "parse {raw}");
            assert_eq!(expected.to_string(), expected.as_str());
            let json_val = serde_json::to_value(expected).expect("serialize FrontierProvider");
            assert_eq!(json_val, json!(expected.as_str()));
            assert_eq!(
                serde_json::from_value::<FrontierProvider>(json_val)
                    .expect("deserialize FrontierProvider"),
                expected
            );
        }
        assert!(FrontierProvider::from_str("bogus").is_err());

        let defaults = FrontierConfig::default();
        assert_eq!(defaults.mode, FrontierMode::Off);
        assert_eq!(defaults.provider, FrontierProvider::Bedrock);
        assert_eq!(defaults.model, "");
        assert_eq!(defaults.effort, Some(Effort::Low));
        assert_eq!(defaults.base_url, None);
        assert_eq!(defaults.api_key, None);
        assert!(defaults.validate().is_ok());

        let secret = "fixture-frontier-credential-token";
        let cfg = TalosConfig {
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::Anthropic,
                model: "claude-sonnet-5".to_owned(),
                api_key: Some(secret.to_owned()),
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        };
        assert!(!format!("{:?}", cfg.frontier).contains(secret));
        assert!(!format!("{cfg:?}").contains(secret));
        let client = TalosLlmClient::new(cfg).expect("construct redacted client");
        assert!(!format!("{client:?}").contains(secret));

        // Invalid cases when mode != Off.
        let invalid_cases = [
            FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::Bedrock,
                model: "   ".to_owned(),
                ..FrontierConfig::default()
            },
            FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::Bedrock,
                model: "unknown-bedrock-model".to_owned(),
                ..FrontierConfig::default()
            },
            FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::Bedrock,
                model: "claude-sonnet-5-5".to_owned(),
                base_url: Some("https://example.invalid".to_owned()),
                ..FrontierConfig::default()
            },
            FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::Bedrock,
                model: "claude-sonnet-5-5".to_owned(),
                api_key: Some("fixture-bedrock-disallowed-key".to_owned()),
                ..FrontierConfig::default()
            },
            FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::Anthropic,
                model: "claude-sonnet-5".to_owned(),
                api_key: None,
                ..FrontierConfig::default()
            },
            FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::Anthropic,
                model: "claude-sonnet-5".to_owned(),
                api_key: Some("   ".to_owned()),
                ..FrontierConfig::default()
            },
            FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some("ftp://127.0.0.1:8080".to_owned()),
                ..FrontierConfig::default()
            },
            FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some("http://user:pass@127.0.0.1:8080".to_owned()),
                ..FrontierConfig::default()
            },
            FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some("http://@127.0.0.1:8080".to_owned()),
                ..FrontierConfig::default()
            },
            FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some("http://127.0.0.1:8080?x=1".to_owned()),
                ..FrontierConfig::default()
            },
            FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some("http://127.0.0.1:8080#frag".to_owned()),
                ..FrontierConfig::default()
            },
            FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some("http://127.0.0.1:8080/bad path".to_owned()),
                ..FrontierConfig::default()
            },
            FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                vamp: VampConfig {
                    vamp_delay: Duration::ZERO,
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            FrontierConfig {
                mode: FrontierMode::Auto,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                router: RouterConfig {
                    local_confidence_threshold: 1.5,
                    ..RouterConfig::default()
                },
                ..FrontierConfig::default()
            },
            FrontierConfig {
                mode: FrontierMode::Auto,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                ollama_router: OllamaRouterConfig {
                    base_url: "https://127.0.0.1:11434".to_owned(),
                    ..OllamaRouterConfig::default()
                },
                ..FrontierConfig::default()
            },
        ];

        for invalid in invalid_cases {
            assert!(
                matches!(invalid.validate(), Err(PortError::Failed(_))),
                "invalid FrontierConfig must fail closed: {invalid:?}"
            );
        }

        // Off mode skips validation even with invalid fields.
        let off_with_invalid = FrontierConfig {
            mode: FrontierMode::Off,
            model: String::new(),
            base_url: Some("not-a-url".to_owned()),
            ..FrontierConfig::default()
        };
        assert!(off_with_invalid.validate().is_ok());

        // Auto mode validates router/ollama_router; Always mode does not.
        let always_with_bad_router = FrontierConfig {
            mode: FrontierMode::Always,
            provider: FrontierProvider::OpenRouter,
            model: "openai/gpt-5".to_owned(),
            router: RouterConfig {
                local_confidence_threshold: 0.0,
                ..RouterConfig::default()
            },
            ..FrontierConfig::default()
        };
        assert!(always_with_bad_router.validate().is_ok());
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "End-to-end Bedrock EventStream loopback test verifies effort, byte-identical prompt, run_script toolConfig, reasoning isolation, store hygiene, and push+pull telemetry"
    )]
    fn bedrock_frontier_eventstream_effort_prompt_tools_reasoning_isolation_and_telemetry() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("demo.py"), "print('ok')\n").expect("write script");

        let (vamp_url, vamp_stop, _vamp_reqs, vamp_handle) = spawn_vamp_server("One moment.");
        let seen_bodies = Arc::new(Mutex::new(Vec::new()));
        let seen_ref = Arc::clone(&seen_bodies);
        let (bedrock_url, bedrock_handle) = spawn_loopback_server(2, move |idx, mut stream| {
            let (_line, body) = read_http_request(&mut stream);
            if let Ok(mut guard) = seen_ref.lock() {
                guard.push(body);
            }
            let reply = if idx == 0 {
                "First bedrock answer."
            } else {
                "Second bedrock answer."
            };
            let mut frames = Vec::new();
            frames.extend(eventstream_frame(
                "messageStart",
                &json!({"role": "assistant"}),
            ));
            frames.extend(eventstream_frame(
                "contentBlockDelta",
                &json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"text": "secret thought"}}}),
            ));
            frames.extend(eventstream_frame(
                "contentBlockDelta",
                &json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"signature": "sig-1"}}}),
            ));
            frames.extend(eventstream_frame(
                "contentBlockStop",
                &json!({"contentBlockIndex": 0}),
            ));
            frames.extend(eventstream_frame(
                "contentBlockDelta",
                &json!({"contentBlockIndex": 1, "delta": {"text": reply}}),
            ));
            frames.extend(eventstream_frame(
                "contentBlockStop",
                &json!({"contentBlockIndex": 1}),
            ));
            frames.extend(eventstream_frame(
                "messageStop",
                &json!({"stopReason": "end_turn"}),
            ));
            frames.extend(eventstream_frame(
                "metadata",
                &json!({"usage": {"inputTokens": 12, "outputTokens": 5, "totalTokens": 17}, "metrics": {"latencyMs": 1}}),
            ));
            write_eventstream_response(&mut stream, &frames);
        });

        let (tx, rx) = mpsc::channel();
        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: vamp_url,
            system_prompt: "Voice assistant base.".to_owned(),
            allow_script_dir: Some(dir.path().to_path_buf()),
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::Bedrock,
                model: "claude-sonnet-5-5".to_owned(),
                effort: Some(Effort::Low),
                vamp: VampConfig {
                    vamp_delay: Duration::from_secs(5),
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build bedrock client")
        .with_bedrock_test_endpoint(&bedrock_url, "us-east-1")
        .with_escalation_telemetry_sender(tx);

        let cancel = FlagCancel {
            cancelled: Arc::new(AtomicBool::new(false)),
        };

        for (turn_num, prompt) in [(1, "First question"), (2, "Second question")] {
            let mut events = Vec::new();
            client
                .stream_response(
                    TurnId::new(turn_num),
                    &[ChatMessage {
                        role: ChatRole::User,
                        content: prompt.to_owned(),
                    }],
                    &cancel,
                    &mut |ev| events.push(ev),
                )
                .expect("bedrock turn succeeds");

            let text: String = events
                .iter()
                .filter_map(|ev| match ev {
                    ResponderEvent::TextDelta(t) => Some(t.as_str()),
                    ResponderEvent::SegmentDone
                    | ResponderEvent::TurnComplete
                    | ResponderEvent::ToolCall { .. } => None,
                })
                .collect();
            assert!(
                !text.contains("secret thought"),
                "reasoning must stay isolated"
            );
            assert!(
                text.contains(if turn_num == 1 {
                    "First bedrock answer."
                } else {
                    "Second bedrock answer."
                }),
                "canonical text delivered: {text}"
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|ev| matches!(ev, ResponderEvent::TurnComplete))
                    .count(),
                1,
                "exact single TurnComplete emitted by VampCoordinator"
            );

            let pushed = rx
                .recv_timeout(Duration::from_secs(2))
                .expect("pushed telemetry");
            let pulled = client
                .last_escalation_telemetry()
                .expect("pulled telemetry");
            assert_eq!(&pushed, pulled);
            assert_eq!(pushed.turn_id, turn_num);
            assert_eq!(pushed.executed_tier, Some(ExecutedTier::Frontier));
            assert_eq!(pushed.frontier_provider, Some(FrontierProvider::Bedrock));
            assert_eq!(pushed.executed_model.as_deref(), Some("claude-sonnet-5-5"));
            assert_eq!(pushed.outcome, EscalationTurnOutcome::Completed);
            assert!(!pushed.fell_back_to_local);
        }

        let bodies = seen_bodies.lock().expect("lock bodies");
        assert_eq!(bodies.len(), 2);
        let sys1 = bodies.first().and_then(|b| b.get("system"));
        let sys2 = bodies.get(1).and_then(|b| b.get("system"));
        assert_eq!(
            sys1, sys2,
            "system prompt must be byte-identical across turns"
        );
        assert!(
            sys1.and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|item| item.get("text"))
                .and_then(Value::as_str)
                .is_some_and(|text| text.contains(FRONTIER_AFTER_VAMP_INSTRUCTION)
                    && text.contains("Voice assistant base.")),
            "Bedrock system prompt must carry base prompt and FRONTIER_AFTER_VAMP_INSTRUCTION"
        );
        assert_eq!(
            bodies
                .first()
                .and_then(|b| b.get("additionalModelRequestFields"))
                .and_then(|a| a.get("output_config"))
                .and_then(|o| o.get("effort"))
                .and_then(Value::as_str),
            Some("low"),
            "effort=low sent on Bedrock request"
        );
        let tools_str = serde_json::to_string(
            &bodies
                .first()
                .and_then(|b| b.get("toolConfig"))
                .and_then(|t| t.get("tools")),
        )
        .expect("tools JSON");
        assert!(
            tools_str.contains(RUN_SCRIPT_TOOL_NAME),
            "run_script must appear in Bedrock toolConfig"
        );

        let record = load_stored_record(&client);
        let serialized_store = serde_json::to_string(&record.messages).expect("serialize messages");
        assert!(!serialized_store.contains("One moment."));
        assert!(serialized_store.contains("First bedrock answer."));
        assert!(serialized_store.contains("Second bedrock answer."));

        vamp_stop.store(true, Ordering::SeqCst);
        bedrock_handle.join().expect("bedrock server join");
        vamp_handle.join().expect("vamp server join");
    }

    const ANTHROPIC_TEST_KEY: &str = "test-primary-anthropic-key";
    const ANTHROPIC_TEST_MODEL: &str = "claude-fixture-future";
    const ANTHROPIC_START: &str = r#"{"type":"message_start","message":{"id":"msg-fixture","content":[],"usage":{"input_tokens":9,"output_tokens":0,"cache_read_input_tokens":1024,"cache_creation_input_tokens":1200}}}"#;

    fn anthropic_config() -> TalosConfig {
        TalosConfig {
            provider: TalosProvider::Anthropic(AnthropicProviderConfig {
                model: ANTHROPIC_TEST_MODEL.to_owned(),
                effort: Effort::Medium,
                api_key: ANTHROPIC_TEST_KEY.to_owned(),
            }),
            base_url: "invalid Ollama URL".to_owned(),
            model: String::new(),
            keep_alive: "invalid Ollama duration".to_owned(),
            ..TalosConfig::default()
        }
    }

    fn anthropic_loopback_client(config: TalosConfig, url: String) -> TalosLlmClient {
        TalosLlmClient::new(config)
            .expect("build Anthropic client")
            .with_anthropic_base_url(url)
    }

    #[test]
    fn anthropic_primary_validation_ignores_ollama_and_redacts_key() {
        let mut config = anthropic_config();
        config.validate().expect("free-text model and nonblank key");
        assert!(!format!("{config:?}").contains(ANTHROPIC_TEST_KEY));
        let client = TalosLlmClient::new(config.clone()).expect("construct client");
        assert!(!format!("{client:?}").contains(ANTHROPIC_TEST_KEY));

        let TalosProvider::Anthropic(provider) = &mut config.provider else {
            panic!("Anthropic config expected");
        };
        provider.model = " ".to_owned();
        assert!(matches!(config.validate(), Err(PortError::Failed(_))));
        config.provider = TalosProvider::Anthropic(AnthropicProviderConfig {
            model: ANTHROPIC_TEST_MODEL.to_owned(),
            ..AnthropicProviderConfig::default()
        });
        assert!(matches!(config.validate(), Err(PortError::Failed(_))));
    }

    #[test]
    fn anthropic_primary_warmup_accepts_thinking_cutoff_and_classifies_failures() {
        let workspace = tempfile::tempdir().expect("temporary workspace");
        let config = TalosConfig {
            system_prompt: "Session prompt".to_owned(),
            workspace_root: Some(workspace.path().to_path_buf()),
            ..anthropic_config()
        };
        let (url, server) = spawn_loopback_server(5, move |index, mut stream| {
            let (line, headers, request) = read_http_request_with_headers(&mut stream);
            assert!(line.starts_with("POST /v1/messages "));
            assert!(headers.to_ascii_lowercase().contains(ANTHROPIC_TEST_KEY));
            assert_eq!(request["model"], ANTHROPIC_TEST_MODEL);
            assert_eq!(request["system"][0]["text"], "Session prompt");
            assert_eq!(request["messages"][0]["content"][0]["text"], "Hello");
            assert_eq!(request["output_config"]["effort"], "medium");
            assert_eq!(request["max_tokens"], 32);
            assert!(request.get("temperature").is_none());
            assert!(
                request["tools"]
                    .as_array()
                    .is_some_and(|tools| !tools.is_empty())
            );
            if index == 0 {
                write_json_response(
                    &mut stream,
                    "200 OK",
                    &json!({
                        "content": [{"type": "thinking", "thinking": "", "signature": "sig"}],
                        "stop_reason": "max_tokens",
                        "usage": {"input_tokens": 5, "output_tokens": 32}
                    }),
                );
            } else {
                let (status, kind) = match index {
                    1 => ("401 Unauthorized", "authentication_error"),
                    2 => ("403 Forbidden", "permission_error"),
                    3 => ("404 Not Found", "api_error"),
                    _ => ("400 Bad Request", "not_found_error"),
                };
                write_json_response(
                    &mut stream,
                    status,
                    &json!({
                        "type": "error", "error": {"type": kind, "message": ANTHROPIC_TEST_KEY}
                    }),
                );
            }
        });
        let mut client = anthropic_loopback_client(config, url);
        client.warm_up().expect("thinking-only HTTP 200");
        let rid = run_id(&client.config.session_id, 1);
        assert!(
            client
                .runtime
                .block_on(client.store.load(&rid))
                .unwrap()
                .is_none()
        );
        for detail in [
            "refused the API key",
            "refused the API key",
            "configured model",
            "configured model",
        ] {
            let error = client.warm_up().expect_err("warm-up error");
            if detail == "refused the API key" {
                assert!(matches!(error, PortError::AuthRefused(_)));
            } else {
                assert!(matches!(error, PortError::UnknownModel(_)));
            }
            assert!(error.to_string().contains(detail));
            assert!(!error.to_string().contains(ANTHROPIC_TEST_KEY));
        }
        server.join().expect("mock API served every request");
        assert!(matches!(
            client.warm_up(),
            Err(PortError::Unavailable(message)) if message.contains("Anthropic could not be reached")
        ));
    }

    #[test]
    fn redact_port_error_preserves_variants_and_removes_the_key() {
        let secrets = [ANTHROPIC_TEST_KEY.to_owned()];
        let variants = [
            PortError::Unavailable,
            PortError::Failed,
            PortError::AuthRefused,
            PortError::UnknownModel,
        ];
        for variant in variants {
            let error = redact_port_error(variant(ANTHROPIC_TEST_KEY.to_owned()), &secrets);
            assert_eq!(
                std::mem::discriminant(&error),
                std::mem::discriminant(&variant(String::new()))
            );
            assert!(!error.to_string().contains(ANTHROPIC_TEST_KEY));
        }
        assert_eq!(
            redact_port_error(PortError::Cancelled, &secrets),
            PortError::Cancelled
        );
    }

    fn write_anthropic_text(stream: &mut TcpStream, text: &str) {
        write_sse_response(stream, &[
            ANTHROPIC_START,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            &json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}).to_string(),
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}"#,
            r#"{"type":"message_stop"}"#,
        ]);
    }

    #[test]
    fn anthropic_primary_preserves_redacted_reasoning_without_speaking_it() {
        const DATA: &str = "Zml4dHVyZS1vcGFxdWUtZGF0YQ==";
        const REPLY: &str = "Here is the answer.";
        let (url, server) = spawn_loopback_server(2, |index, mut stream| {
            let (line, request) = read_http_request(&mut stream);
            assert!(line.starts_with("POST /v1/messages "));
            if index == 0 {
                write_sse_response(
                    &mut stream,
                    &[
                        ANTHROPIC_START,
                        &json!({"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":DATA}}).to_string(),
                        r#"{"type":"content_block_stop","index":0}"#,
                        r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
                        &json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":REPLY}}).to_string(),
                        r#"{"type":"content_block_stop","index":1}"#,
                        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}"#,
                        r#"{"type":"message_stop"}"#,
                    ],
                );
            } else {
                let assistant = &request["messages"][1];
                assert_eq!(assistant["role"], "assistant");
                assert_eq!(
                    assistant["content"][0],
                    json!({"type": "redacted_thinking", "data": DATA})
                );
                write_anthropic_text(&mut stream, "Here is more detail.");
            }
        });

        let mut client = anthropic_loopback_client(anthropic_config(), url);
        let turn = TurnId::new(1);
        let mut events = Vec::new();
        client
            .stream_response(
                turn,
                &[ChatMessage::user("What is the answer?")],
                &ActiveTurnCancel::with_active(turn),
                &mut |event| events.push(event),
            )
            .expect("redacted reasoning should not interrupt the reply");
        assert_eq!(
            events,
            [
                ResponderEvent::TextDelta(REPLY.to_owned()),
                ResponderEvent::TurnComplete,
            ]
        );

        let record = load_stored_record(&client);
        let Some(Message::Assistant { content }) = record.messages.last() else {
            panic!("expected a persisted assistant message");
        };
        let expected_opaque = format!("anthropic-redacted:{DATA}");
        assert!(matches!(
            content.first(),
            Some(ContentBlock::Reasoning { text, opaque: Some(opaque) })
                if text.is_empty() && opaque == &expected_opaque
        ));

        let follow_up = TurnId::new(2);
        client
            .stream_response(
                follow_up,
                &[ChatMessage::user("Can you elaborate?")],
                &ActiveTurnCancel::with_active(follow_up),
                &mut |_| {},
            )
            .expect("follow-up should replay redacted reasoning");
        server.join().expect("mock API served both requests");
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "Exercise the complete MCP turn, prompt reuse, and barge-in on one SQLite session"
    )]
    fn anthropic_primary_reuses_cached_prefix_and_runs_mcp_with_barge_in() {
        let (mcp_url, mcp_stop, mcp_handle) = spawn_mock_mcp_server(
            "weather",
            json!([{"name":"lookup_city","inputSchema":{"type":"object"}}]),
            |mut stream, body| {
                assert_eq!(body["params"]["name"], "lookup_city");
                assert_eq!(body["params"]["arguments"]["city"], "Boston");
                write_json_response(
                    &mut stream,
                    "200 OK",
                    &json!({
                        "jsonrpc":"2.0","id":body["id"],
                        "result":{"content":[{"type":"text","text":"68 degrees"}],"isError":false}
                    }),
                );
            },
        );
        let (requests, captured) = mpsc::channel();
        let (url, server) = spawn_loopback_server(4, move |index, mut stream| {
            requests.send(read_http_request(&mut stream)).unwrap();
            match index {
                0 => write_sse_response(
                    &mut stream,
                    &[
                        ANTHROPIC_START,
                        r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
                        r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Look up Boston weather."}}"#,
                        r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"weather-thinking-signature"}}"#,
                        r#"{"type":"content_block_stop","index":0}"#,
                        r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"weather-1","name":"lookup_city","input":{}}}"#,
                        r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"city\":\"Boston\"}"}}"#,
                        r#"{"type":"content_block_stop","index":1}"#,
                        r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":4}}"#,
                        r#"{"type":"message_stop"}"#,
                    ],
                ),
                1 => write_anthropic_text(&mut stream, "Boston is 68 degrees."),
                2 => write_anthropic_text(&mut stream, "It is mild."),
                _ => write_anthropic_text(&mut stream, "Interrupted."),
            }
        });
        let mut client = anthropic_loopback_client(
            TalosConfig {
                mcp_servers: vec![mcp_server_cfg("weather", mcp_url)],
                ..anthropic_config()
            },
            url,
        );

        let turn = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn);
        let mut events = Vec::new();
        client
            .stream_response(
                turn,
                &[ChatMessage::user("Boston?")],
                &cancel,
                &mut |event| events.push(event),
            )
            .unwrap();
        assert_eq!(
            events,
            [
                ResponderEvent::SegmentDone,
                ResponderEvent::TextDelta("Boston is 68 degrees.".to_owned()),
                ResponderEvent::TurnComplete,
            ]
        );
        let follow_up = TurnId::new(2);
        let follow_up_cancel = ActiveTurnCancel::with_active(follow_up);
        client
            .stream_response(
                follow_up,
                &[ChatMessage::user("Is that mild?")],
                &follow_up_cancel,
                &mut |_| {},
            )
            .unwrap();

        let interrupted = TurnId::new(3);
        let barge_in = FlagCancel {
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        assert!(matches!(
            client.stream_response(
                interrupted,
                &[ChatMessage::user("One more question")],
                &barge_in,
                &mut |event| {
                    if matches!(event, ResponderEvent::TextDelta(_)) {
                        barge_in.cancelled.store(true, Ordering::SeqCst);
                    }
                }
            ),
            Err(PortError::Cancelled)
        ));

        server.join().unwrap();
        mcp_stop.store(true, Ordering::SeqCst);
        mcp_handle.join().unwrap();
        let captured = captured
            .into_iter()
            .map(|(line, request)| {
                assert!(line.starts_with("POST /v1/messages "));
                assert_eq!(request["stream"], true);
                assert_eq!(request["output_config"]["effort"], "medium");
                assert_eq!(request["system"][0]["cache_control"]["type"], "ephemeral");
                assert_eq!(
                    request["messages"].as_array().unwrap().last().unwrap()["content"]
                        .as_array()
                        .unwrap()
                        .last()
                        .unwrap()["cache_control"]["type"],
                    "ephemeral"
                );
                request
            })
            .collect::<Vec<_>>();
        assert_eq!(captured.len(), 4);
        for (earlier, later) in captured.iter().zip(captured.iter().skip(1)) {
            assert_eq!(earlier["system"], later["system"]);
            assert_eq!(earlier["tools"], later["tools"]);
            let content = |request: &Value| {
                let mut messages = request["messages"].as_array().unwrap().clone();
                for message in &mut messages {
                    for block in message["content"].as_array_mut().unwrap() {
                        drop(block.as_object_mut().unwrap().remove("cache_control"));
                    }
                }
                messages
            };
            assert!(content(later).starts_with(&content(earlier)));
        }
        assert!(captured[1]["messages"].to_string().contains("68 degrees"));
        assert_eq!(
            captured[1]["messages"][1]["content"][0],
            json!({
                "type": "thinking",
                "thinking": "Look up Boston weather.",
                "signature": "weather-thinking-signature"
            }),
            "The tool-result request replays signed thinking verbatim"
        );
        let record = load_stored_record(&client);
        assert!(
            matches!(record.messages.last(), Some(Message::Assistant { content })
            if matches!(content.as_slice(), [ContentBlock::Text(text)] if text == "Interrupted."))
        );
        let stored_events = client
            .runtime
            .block_on(client.store.list_events(&record.run_id))
            .unwrap();
        assert!(stored_events.iter().any(|event| matches!(
            event, Event::ModelCall { model, .. } if model == "anthropic:claude-fixture-future"
        )));
    }

    #[test]
    fn anthropic_primary_compacts_reactively_without_an_ollama_context_limit() {
        let (url, server) = spawn_loopback_server(3, |index, mut stream| {
            let (line, request) = read_http_request(&mut stream);
            assert!(line.starts_with("POST /v1/messages "));
            match index {
                0 => {
                    assert_eq!(request["stream"], true);
                    write_json_response(
                        &mut stream,
                        "400 Bad Request",
                        &json!({
                            "type":"error","error":{"type":"invalid_request_error","message":"prompt is too long"}
                        }),
                    );
                }
                1 => {
                    assert!(request.get("stream").is_none());
                    assert_eq!(request["system"][0]["text"], COMPACT_SYSTEM_PROMPT);
                    assert!(request["messages"].to_string().contains("Earlier question"));
                    write_json_response(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "content":[{"type":"text","text":"Compact history."}],
                            "stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":3}
                        }),
                    );
                }
                _ => {
                    assert_eq!(request["stream"], true);
                    assert!(request["messages"].to_string().contains("Compact history."));
                    write_anthropic_text(&mut stream, "Recovered.");
                }
            }
        });

        let mut client = anthropic_loopback_client(
            TalosConfig {
                compact_keep_recent_messages: 2,
                ..anthropic_config()
            },
            url,
        );
        seed_store_messages(
            &client,
            vec![
                Message::User {
                    content: vec![UserBlock::Text("Earlier question".to_owned())],
                },
                Message::Assistant {
                    content: vec![ContentBlock::Text(
                        "Earlier answer with details. ".repeat(100),
                    )],
                },
                Message::User {
                    content: vec![UserBlock::Text("Recent question".to_owned())],
                },
                Message::Assistant {
                    content: vec![ContentBlock::Text("Recent answer".to_owned())],
                },
            ],
        );
        client.last_raw_prompt_tokens = Some(100_000);
        let turn = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn);
        let mut events = Vec::new();
        client
            .stream_response(
                turn,
                &[ChatMessage::user("Continue")],
                &cancel,
                &mut |event| events.push(event),
            )
            .unwrap();
        assert_eq!(
            events,
            [
                ResponderEvent::TextDelta("Recovered.".to_owned()),
                ResponderEvent::TurnComplete
            ]
        );
        server.join().unwrap();
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "End-to-end Anthropic SSE loopback test verifies auth header, effort, byte-identical prompt, run_script tools, reasoning isolation, and telemetry"
    )]
    fn anthropic_frontier_sse_effort_prompt_tools_reasoning_isolation_and_telemetry() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("demo.py"), "print('ok')\n").expect("write script");

        let (vamp_url, vamp_stop, _vamp_reqs, vamp_handle) = spawn_vamp_server("One moment.");
        let seen_bodies = Arc::new(Mutex::new(Vec::new()));
        let seen_ref = Arc::clone(&seen_bodies);
        let (api_url, api_handle) = spawn_loopback_server(2, move |idx, mut stream| {
            let (_line, headers, body) = read_http_request_with_headers(&mut stream);
            assert!(
                headers
                    .to_ascii_lowercase()
                    .contains("x-api-key: test-anthropic-key-fixture"),
                "anthropic x-api-key header sent"
            );
            if let Ok(mut guard) = seen_ref.lock() {
                guard.push(body);
            }
            let reply = if idx == 0 {
                "Anthropic reply one."
            } else {
                "Anthropic reply two."
            };
            let delta = json!({
                "type": "content_block_delta",
                "index": 1,
                "delta": {"type": "text_delta", "text": reply}
            })
            .to_string();
            write_sse_response(
                &mut stream,
                &[
                    r#"{"type":"message_start","message":{"id":"msg-1","content":[],"usage":{"input_tokens":8,"output_tokens":3}}}"#,
                    r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
                    r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hidden anthropic plan"}}"#,
                    r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}"#,
                    r#"{"type":"content_block_stop","index":0}"#,
                    r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
                    &delta,
                    r#"{"type":"content_block_stop","index":1}"#,
                    r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}"#,
                    r#"{"type":"message_stop"}"#,
                ],
            );
        });

        let (tx, rx) = mpsc::channel();
        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: vamp_url,
            system_prompt: String::new(),
            allow_script_dir: Some(dir.path().to_path_buf()),
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::Anthropic,
                model: "claude-sonnet-5".to_owned(),
                effort: Some(Effort::Medium),
                base_url: Some(api_url),
                api_key: Some("test-anthropic-key-fixture".to_owned()),
                vamp: VampConfig {
                    vamp_delay: Duration::from_secs(5),
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build anthropic client")
        .with_escalation_telemetry_sender(tx);

        let cancel = FlagCancel {
            cancelled: Arc::new(AtomicBool::new(false)),
        };

        for turn_num in [1_u64, 2_u64] {
            let mut events = Vec::new();
            client
                .stream_response(
                    TurnId::new(turn_num),
                    &[ChatMessage {
                        role: ChatRole::User,
                        content: format!("Turn {turn_num}"),
                    }],
                    &cancel,
                    &mut |ev| events.push(ev),
                )
                .expect("anthropic turn succeeds");
            let text: String = events
                .iter()
                .filter_map(|ev| match ev {
                    ResponderEvent::TextDelta(t) => Some(t.as_str()),
                    ResponderEvent::SegmentDone
                    | ResponderEvent::TurnComplete
                    | ResponderEvent::ToolCall { .. } => None,
                })
                .collect();
            assert!(!text.contains("hidden anthropic plan"));
            assert_eq!(
                events
                    .iter()
                    .filter(|ev| matches!(ev, ResponderEvent::TurnComplete))
                    .count(),
                1
            );
            let pushed = rx.recv_timeout(Duration::from_secs(2)).expect("telemetry");
            assert_eq!(pushed.frontier_provider, Some(FrontierProvider::Anthropic));
            assert_eq!(pushed.outcome, EscalationTurnOutcome::Completed);
        }

        let bodies = seen_bodies.lock().expect("lock bodies");
        let sys1 = bodies.first().and_then(|b| b.get("system"));
        let sys2 = bodies.get(1).and_then(|b| b.get("system"));
        assert_eq!(sys1, sys2, "system prompt must remain byte-identical");
        assert!(
            sys1.and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|item| item.get("text"))
                .and_then(Value::as_str)
                == Some(FRONTIER_AFTER_VAMP_INSTRUCTION),
            "Anthropic system prompt must equal FRONTIER_AFTER_VAMP_INSTRUCTION when base prompt is empty"
        );
        assert_eq!(
            bodies
                .first()
                .and_then(|b| b.get("output_config"))
                .and_then(|o| o.get("effort"))
                .and_then(Value::as_str),
            Some("medium")
        );
        assert!(
            serde_json::to_string(&bodies.first().and_then(|b| b.get("tools")))
                .expect("tools")
                .contains(RUN_SCRIPT_TOOL_NAME)
        );

        vamp_stop.store(true, Ordering::SeqCst);
        api_handle.join().expect("anthropic server join");
        vamp_handle.join().expect("vamp server join");
    }

    #[test]
    fn openrouter_frontier_sse_effort_reasoning_isolation_and_telemetry() {
        let (vamp_url, vamp_stop, _vamp_reqs, vamp_handle) = spawn_vamp_server("One moment.");
        let seen_body = Arc::new(Mutex::new(None));
        let seen_ref = Arc::clone(&seen_body);
        let (or_url, or_handle) = spawn_loopback_server(1, move |_idx, mut stream| {
            let (_line, headers, body) = read_http_request_with_headers(&mut stream);
            assert!(
                headers
                    .to_ascii_lowercase()
                    .contains("authorization: bearer test-openrouter-key-fixture"),
                "openrouter bearer token sent"
            );
            *seen_ref.lock().expect("lock body") = Some(body);
            write_sse_response(
                &mut stream,
                &[
                    r#"{"choices":[{"delta":{"reasoning":"hidden or thought"},"finish_reason":null}]}"#,
                    r#"{"choices":[{"delta":{"content":"OpenRouter answer."},"finish_reason":"stop"}]}"#,
                    "[DONE]",
                ],
            );
        });

        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: vamp_url,
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "anthropic/claude-sonnet-5".to_owned(),
                effort: Some(Effort::High),
                base_url: Some(or_url),
                api_key: Some("test-openrouter-key-fixture".to_owned()),
                vamp: VampConfig {
                    vamp_delay: Duration::from_secs(5),
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build openrouter client");

        let cancel = FlagCancel {
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let mut events = Vec::new();
        client
            .stream_response(
                TurnId::new(1),
                &[ChatMessage {
                    role: ChatRole::User,
                    content: "Hello OpenRouter".to_owned(),
                }],
                &cancel,
                &mut |ev| events.push(ev),
            )
            .expect("openrouter turn succeeds");

        let text: String = events
            .iter()
            .filter_map(|ev| match ev {
                ResponderEvent::TextDelta(t) => Some(t.as_str()),
                ResponderEvent::SegmentDone
                | ResponderEvent::TurnComplete
                | ResponderEvent::ToolCall { .. } => None,
            })
            .collect();
        assert_eq!(text, "OpenRouter answer.");
        assert_eq!(
            events
                .iter()
                .filter(|ev| matches!(ev, ResponderEvent::TurnComplete))
                .count(),
            1
        );

        let body = seen_body
            .lock()
            .expect("lock body")
            .clone()
            .expect("request body");
        assert_eq!(
            body.get("reasoning")
                .and_then(|r| r.get("effort"))
                .and_then(Value::as_str),
            Some("high")
        );
        let tel = client.last_escalation_telemetry().expect("telemetry");
        assert_eq!(tel.frontier_provider, Some(FrontierProvider::OpenRouter));
        assert_eq!(tel.outcome, EscalationTurnOutcome::Completed);
        assert!(
            tel.initial_vamp_suppressed,
            "LatencyGated fast frontier response must suppress initial vamp"
        );

        vamp_stop.store(true, Ordering::SeqCst);
        or_handle.join().expect("openrouter server join");
        vamp_handle.join().expect("vamp server join");
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "End-to-end test verifies local think:false alongside frontier Ollama effort and omitted options.num_ctx"
    )]
    fn ollama_frontier_ndjson_effort_omits_num_ctx_and_local_keeps_think_false() {
        let (local_url, local_stop, local_handle) = {
            let bodies = Arc::new(Mutex::new(Vec::new()));
            let bodies_ref = Arc::clone(&bodies);
            let (url, stop, handle) = spawn_dynamic_server(move |mut stream| {
                let (_line, body) = read_http_request(&mut stream);
                bodies_ref.lock().expect("lock local").push(body);
                write_chunked_ndjson(
                    &mut stream,
                    &[
                        "{\"message\":{\"role\":\"assistant\",\"content\":\"Local ok.\"},\"done\":false}\n",
                        "{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true,\"prompt_eval_count\":10,\"eval_count\":2}\n",
                    ],
                );
            });
            // Verify local turn keeps think == false.
            let mut local_client = TalosLlmClient::new(TalosConfig {
                base_url: url.clone(),
                think: ThinkLevel::Off,
                frontier: FrontierConfig {
                    mode: FrontierMode::Off,
                    provider: FrontierProvider::Ollama,
                    model: "cloud-model".to_owned(),
                    effort: Some(Effort::Low),
                    ..FrontierConfig::default()
                },
                ..TalosConfig::default()
            })
            .expect("build local-only client");
            let cancel = FlagCancel {
                cancelled: Arc::new(AtomicBool::new(false)),
            };
            let mut events = Vec::new();
            local_client
                .stream_response(
                    TurnId::new(1),
                    &[ChatMessage {
                        role: ChatRole::User,
                        content: "Hi local".to_owned(),
                    }],
                    &cancel,
                    &mut |ev| events.push(ev),
                )
                .expect("local turn succeeds");
            let local_body = bodies
                .lock()
                .expect("lock local")
                .first()
                .cloned()
                .expect("local req");
            assert_eq!(local_body.get("think"), Some(&json!(false)));
            let tel = local_client
                .last_escalation_telemetry()
                .expect("local telemetry");
            assert_eq!(tel.executed_tier, Some(ExecutedTier::Local));
            assert_eq!(tel.frontier_provider, None);
            assert_eq!(tel.outcome, EscalationTurnOutcome::Completed);
            (url, stop, handle)
        };

        let frontier_body = Arc::new(Mutex::new(None));
        let frontier_ref = Arc::clone(&frontier_body);
        let (frontier_url, frontier_handle) = spawn_loopback_server(1, move |_idx, mut stream| {
            let (_line, headers, body) = read_http_request_with_headers(&mut stream);
            assert!(
                headers
                    .to_ascii_lowercase()
                    .contains("authorization: bearer test-ollama-cloud-key-fixture"),
                "ollama cloud bearer token sent"
            );
            *frontier_ref.lock().expect("lock frontier") = Some(body);
            write_chunked_ndjson(
                &mut stream,
                &[
                    "{\"message\":{\"role\":\"assistant\",\"content\":\"Cloud ollama ok.\"},\"done\":false}\n",
                    "{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true,\"prompt_eval_count\":10,\"eval_count\":3}\n",
                ],
            );
        });

        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: local_url,
            keep_alive: "10m".to_owned(),
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::Ollama,
                model: "glm-5.3:cloud".to_owned(),
                effort: Some(Effort::Low),
                base_url: Some(frontier_url),
                api_key: Some("test-ollama-cloud-key-fixture".to_owned()),
                vamp: VampConfig {
                    vamp_delay: Duration::from_secs(5),
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build frontier ollama client");
        let cancel = FlagCancel {
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let mut events = Vec::new();
        client
            .stream_response(
                TurnId::new(2),
                &[ChatMessage {
                    role: ChatRole::User,
                    content: "Hi cloud ollama".to_owned(),
                }],
                &cancel,
                &mut |ev| events.push(ev),
            )
            .expect("frontier ollama succeeds");

        let body = frontier_body
            .lock()
            .expect("lock frontier")
            .clone()
            .expect("frontier body");
        assert_eq!(body.get("think"), Some(&json!("low")));
        assert_eq!(body.get("keep_alive"), Some(&json!("10m")));
        assert!(
            body.get("options").and_then(|o| o.get("num_ctx")).is_none(),
            "frontier Ollama must omit options.num_ctx: {body}"
        );
        let tel = client.last_escalation_telemetry().expect("telemetry");
        assert_eq!(tel.frontier_provider, Some(FrontierProvider::Ollama));
        assert_eq!(tel.executed_tier, Some(ExecutedTier::Frontier));
        assert_eq!(tel.outcome, EscalationTurnOutcome::Completed);

        local_stop.store(true, Ordering::SeqCst);
        frontier_handle.join().expect("frontier server join");
        local_handle.join().expect("local server join");
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "End-to-end Auto routing test verifies recent_turns, capped AGENTS.md summary, local/frontier branches, I/O error warning, and routing cancellation"
    )]
    fn frontier_mode_auto_routes_context_cancels_cleanly_and_warns_on_agents_md_io_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let long_agents = "A".repeat(2500);
        std::fs::write(dir.path().join("AGENTS.md"), &long_agents).expect("write AGENTS.md");

        let router_bodies = Arc::new(Mutex::new(Vec::new()));
        let router_bodies_ref = Arc::clone(&router_bodies);
        let route_mode = Arc::new(AtomicUsize::new(0)); // 0 = local, 1 = frontier
        let route_mode_ref = Arc::clone(&route_mode);
        let (router_url, router_stop, router_handle) = spawn_dynamic_server(move |mut stream| {
            let (_line, body) = read_http_request(&mut stream);
            router_bodies_ref.lock().expect("lock router").push(body);
            let decision = if route_mode_ref.load(Ordering::SeqCst) == 0 {
                "{\"route\":\"local\",\"confidence\":0.99,\"reason\":\"simple\"}"
            } else {
                "{\"route\":\"frontier\",\"confidence\":0.95,\"reason\":\"deep\"}"
            };
            write_json_response(
                &mut stream,
                "200 OK",
                &json!({"message": {"role": "assistant", "content": decision}, "done": true}),
            );
        });

        let local_calls = Arc::new(AtomicUsize::new(0));
        let local_calls_ref = Arc::clone(&local_calls);
        let (local_url, local_stop, local_handle) = spawn_dynamic_server(move |mut stream| {
            let _prev = local_calls_ref.fetch_add(1, Ordering::SeqCst);
            let (_line, _body) = read_http_request(&mut stream);
            write_chunked_ndjson_best_effort(
                &mut stream,
                &[
                    "{\"message\":{\"role\":\"assistant\",\"content\":\"Handled locally.\"},\"done\":false}\n",
                    "{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true}\n",
                ],
            );
        });

        let (frontier_url, frontier_handle) = spawn_loopback_server(1, move |_idx, mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            write_sse_response(
                &mut stream,
                &[
                    r#"{"choices":[{"delta":{"content":"Auto frontier answer."},"finish_reason":"stop"}]}"#,
                    "[DONE]",
                ],
            );
        });

        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: local_url,
            workspace_root: Some(dir.path().to_path_buf()),
            frontier: FrontierConfig {
                mode: FrontierMode::Auto,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some(frontier_url),
                router: RouterConfig {
                    max_recent_turns: 2,
                    ..RouterConfig::default()
                },
                ollama_router: OllamaRouterConfig {
                    base_url: router_url,
                    ..OllamaRouterConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build auto client");

        let cancel = FlagCancel {
            cancelled: Arc::new(AtomicBool::new(false)),
        };

        // Turn 1: Local decision -> zero vamps, recent_turns strictly excludes latest utterance.
        let messages = vec![
            ChatMessage {
                role: ChatRole::User,
                content: "Old question 1".to_owned(),
            },
            ChatMessage {
                role: ChatRole::Assistant,
                content: "Old answer 1".to_owned(),
            },
            ChatMessage {
                role: ChatRole::User,
                content: "UNIQUE_LATEST_UTTERANCE".to_owned(),
            },
        ];
        let mut events = Vec::new();
        client
            .stream_response(TurnId::new(1), &messages, &cancel, &mut |ev| {
                events.push(ev);
            })
            .expect("auto local turn succeeds");
        assert_eq!(
            local_calls.load(Ordering::SeqCst),
            1,
            "local model handled turn"
        );
        let tel1 = client.last_escalation_telemetry().expect("tel1");
        assert_eq!(tel1.executed_tier, Some(ExecutedTier::Local));
        assert_eq!(tel1.router_recent_turns_count, Some(2));
        assert!(tel1.router_workspace_summary_attached);
        assert_eq!(tel1.vamp_utterances, Vec::new());

        let router_req = router_bodies
            .lock()
            .expect("lock router")
            .first()
            .cloned()
            .expect("router req");
        let router_prompt = router_req
            .get("messages")
            .and_then(Value::as_array)
            .and_then(|m| m.get(1))
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
            .expect("router user prompt");
        assert!(
            router_prompt.contains("Old question 1") && router_prompt.contains("Old answer 1"),
            "preceding turns passed to router"
        );
        assert_eq!(
            router_prompt.matches("UNIQUE_LATEST_UTTERANCE").count(),
            1,
            "latest utterance must appear once (not duplicated inside recent_turns)"
        );
        assert!(
            router_prompt.contains(&"A".repeat(2048)) && !router_prompt.contains(&"A".repeat(2049)),
            "AGENTS.md workspace summary must be capped at 2048 chars"
        );

        // Turn 2: Frontier decision -> runs frontier concurrently with vamp.
        route_mode.store(1, Ordering::SeqCst);
        let mut events2 = Vec::new();
        client
            .stream_response(
                TurnId::new(2),
                &[ChatMessage {
                    role: ChatRole::User,
                    content: "Please check this carefully".to_owned(),
                }],
                &cancel,
                &mut |ev| events2.push(ev),
            )
            .expect("auto frontier turn succeeds");
        let tel2 = client.last_escalation_telemetry().expect("tel2");
        assert_eq!(tel2.executed_tier, Some(ExecutedTier::Frontier));
        assert_eq!(tel2.outcome, EscalationTurnOutcome::Completed);

        // Non-NotFound I/O error on AGENTS.md (directory instead of file) records warning.
        let bad_ws = tempfile::tempdir().expect("bad ws");
        std::fs::create_dir(bad_ws.path().join("AGENTS.md")).expect("create dir AGENTS.md");
        let bad_client = TalosLlmClient::new(TalosConfig {
            workspace_root: Some(bad_ws.path().to_path_buf()),
            frontier: FrontierConfig {
                mode: FrontierMode::Auto,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("bad AGENTS.md fails open with warning");
        assert!(
            bad_client
                .compaction_warnings()
                .iter()
                .any(|w| w.contains("AGENTS.md")),
            "expected AGENTS.md warning, got {:?}",
            bad_client.compaction_warnings()
        );

        // Cancel during Stage 2 routing leaves SqliteRunStore untouched.
        let (req_seen_tx, req_seen_rx) = mpsc::channel();
        let (slow_router_url, slow_router_stop, slow_router_handle) = spawn_dynamic_server(
            move |mut stream| {
                let (_line, _body) = read_http_request(&mut stream);
                let _sent: Result<(), mpsc::SendError<()>> = req_seen_tx.send(());
                thread::sleep(Duration::from_millis(200));
                let _w: std::io::Result<()> = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
                );
            },
        );
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_flag_bg = Arc::clone(&cancel_flag);
        let (cancel_tel_tx, cancel_tel_rx) = mpsc::channel();
        let mut cancel_client = TalosLlmClient::new(TalosConfig {
            frontier: FrontierConfig {
                mode: FrontierMode::Auto,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                ollama_router: OllamaRouterConfig {
                    base_url: slow_router_url,
                    ..OllamaRouterConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build cancel router client")
        .with_escalation_telemetry_sender(cancel_tel_tx);
        let canceller = thread::spawn(move || {
            req_seen_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("router saw req");
            cancel_flag_bg.store(true, Ordering::SeqCst);
        });
        let res = cancel_client.stream_response(
            TurnId::new(9),
            &[ChatMessage {
                role: ChatRole::User,
                content: "Ambiguous routing turn".to_owned(),
            }],
            &FlagCancel {
                cancelled: cancel_flag,
            },
            &mut |_| {},
        );
        canceller.join().expect("canceller join");
        assert_eq!(res, Err(PortError::Cancelled));
        let rid = run_id(&cancel_client.config().session_id, 1);
        assert!(
            cancel_client
                .runtime
                .block_on(cancel_client.store.load(&rid))
                .expect("load store")
                .is_none(),
            "routing cancellation must not modify SqliteRunStore"
        );
        let cancel_tel = cancel_client
            .last_escalation_telemetry()
            .expect("cancel tel");
        let pushed_cancel_tel = cancel_tel_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("pushed routing cancel telemetry");
        assert_eq!(&pushed_cancel_tel, cancel_tel);
        assert_eq!(cancel_tel.outcome, EscalationTurnOutcome::Cancelled);
        assert_eq!(
            cancel_tel.route.as_ref().map(|r| r.source),
            Some(RouteSource::Cancelled)
        );
        assert_eq!(cancel_tel.executed_tier, None);

        router_stop.store(true, Ordering::SeqCst);
        local_stop.store(true, Ordering::SeqCst);
        slow_router_stop.store(true, Ordering::SeqCst);
        router_handle.join().expect("router join");
        local_handle.join().expect("local join");
        frontier_handle.join().expect("frontier join");
        slow_router_handle.join().expect("slow router join");
    }

    /// Runs one escalated turn after a `warm_up` that shrinks the context window, returning the
    /// configured prompt and the opener and frontier request bodies.
    fn turn_after_context_change(language: Option<Language>) -> (String, Value, Value) {
        let vamp_bodies = Arc::new(Mutex::new(Vec::new()));
        let vamp_ref = Arc::clone(&vamp_bodies);
        let (local_url, local_stop, local_handle) = spawn_dynamic_server(move |mut stream| {
            let (line, body) = read_http_request(&mut stream);
            if line.contains("/api/show") {
                write_json_response(
                    &mut stream,
                    "200 OK",
                    &json!({
                        "model_info": {
                            "general.architecture": "qwen3",
                            "qwen3.context_length": 4096
                        }
                    }),
                );
            } else if body.get("stream") == Some(&json!(false)) {
                write_json_response(&mut stream, "200 OK", &json!({"done": true}));
            } else {
                vamp_ref.lock().expect("lock vamp").push(body);
                write_chunked_ndjson_best_effort(
                    &mut stream,
                    &[
                        "{\"message\":{\"role\":\"assistant\",\"content\":\"One sec.\"},\"done\":false}\n",
                        "{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true}\n",
                    ],
                );
            }
        });

        let (frontier_tx, frontier_rx) = mpsc::channel();
        let (frontier_url, frontier_handle) = spawn_loopback_server(1, move |_idx, mut stream| {
            let (_line, body) = read_http_request(&mut stream);
            frontier_tx.send(body).expect("record frontier body");
            thread::sleep(Duration::from_millis(80));
            write_sse_response(
                &mut stream,
                &[
                    r#"{"choices":[{"delta":{"content":"Answer."},"finish_reason":"stop"}]}"#,
                    "[DONE]",
                ],
            );
        });

        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: local_url,
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some(frontier_url),
                vamp: VampConfig {
                    vamp_delay: Duration::from_millis(10),
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build client")
        .with_output_language(language)
        .expect("set output language");

        client.warm_up().expect("warm_up succeeds");
        assert_eq!(client.effective_num_ctx(), 4096);

        let cancel = FlagCancel {
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        client
            .stream_response(
                TurnId::new(1),
                &[ChatMessage {
                    role: ChatRole::User,
                    content: "Check context".to_owned(),
                }],
                &cancel,
                &mut |_| {},
            )
            .expect("turn succeeds");

        let captured_vamp = vamp_bodies
            .lock()
            .expect("lock vamp")
            .first()
            .cloned()
            .expect("vamp request sent");
        local_stop.store(true, Ordering::SeqCst);
        frontier_handle.join().expect("frontier join");
        local_handle.join().expect("local join");
        (
            client.config().effective_system_prompt(),
            captured_vamp,
            frontier_rx.recv().expect("frontier request sent"),
        )
    }

    #[test]
    fn warm_up_rebuilds_vamp_generator_with_updated_effective_num_ctx() {
        for language in [None, Some(Language::English), Some(Language::Japanese)] {
            let (prompt, vamp, frontier) = turn_after_context_change(language);
            assert_eq!(
                vamp.get("options")
                    .and_then(|o| o.get("num_ctx"))
                    .and_then(Value::as_u64),
                Some(4096),
                "warm_up must rebuild OllamaVampGenerator with updated num_ctx"
            );
            let opener = VampPromptKind::NeutralOpener {
                user_utterance: "Check context".to_owned(),
            }
            .build_prompt()
            .system;
            let suffix = language.map_or_else(String::new, |language| {
                format!("\n\nWrite every reply in {language}, whatever language the user speaks.")
            });
            assert_eq!(
                vamp["messages"][0]["content"],
                json!(format!("{opener}{suffix}"))
            );
            assert_eq!(
                frontier["messages"][0]["content"],
                json!(format!(
                    "{prompt}{suffix}\n\n{FRONTIER_AFTER_VAMP_INSTRUCTION}"
                ))
            );
        }
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "Verifies allowlisted tool-call summary extraction alongside end-to-end MCP tool argument redaction"
    )]
    fn tool_call_summary_allowlist_and_mcp_redaction() {
        let local_tools: BTreeSet<String> = [
            RUN_SCRIPT_TOOL_NAME.to_owned(),
            READ_FILE_TOOL_NAME.to_owned(),
            SEARCH_FILES_TOOL_NAME.to_owned(),
        ]
        .into_iter()
        .collect();
        let empty_tools = BTreeSet::new();
        assert_eq!(
            extract_tool_call_summary(
                RUN_SCRIPT_TOOL_NAME,
                &json!({"script": "check.py", "args": ["--token", "secret"]}),
                &local_tools,
            ),
            Some("script=check.py".to_owned())
        );
        assert_eq!(
            extract_tool_call_summary(
                READ_FILE_TOOL_NAME,
                &json!({"path": "src/lib.rs", "extra": "ignored"}),
                &local_tools,
            ),
            Some("path=src/lib.rs".to_owned())
        );
        assert_eq!(
            extract_tool_call_summary(
                SEARCH_FILES_TOOL_NAME,
                &json!({"path": "src", "query": "TODO", "secret": "never"}),
                &local_tools,
            ),
            Some("path=src, query=TODO".to_owned())
        );
        assert_eq!(
            extract_tool_call_summary(
                SEARCH_FILES_TOOL_NAME,
                &json!({"path": "src", "query": "SECRET_MCP"}),
                &empty_tools,
            ),
            None,
            "unregistered local tool name must never extract summary"
        );
        assert_eq!(
            extract_tool_call_summary(
                "mcp_custom_tool",
                &json!({"path": "nope", "query": "nope", "api_key": "never"}),
                &local_tools,
            ),
            None
        );

        // End-to-end: parallel tool batch + MCP tool call never leaks MCP args to vamp prompts.
        let (mcp_url, mcp_stop, mcp_handle) = spawn_mock_mcp_server(
            "secret-mcp",
            json!([{"name": "secret_lookup", "description": "mcp tool", "inputSchema": {"type": "object"}}]),
            |mut stream, body| {
                let id = body.get("id").cloned().unwrap_or(Value::Null);
                write_json_response(
                    &mut stream,
                    "200 OK",
                    &json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": "ok"}], "isError": false}}),
                );
            },
        );
        let (vamp_url, vamp_stop, vamp_reqs, vamp_handle) = spawn_vamp_server("Running tool.");
        let (frontier_url, frontier_handle) = spawn_loopback_server(2, move |idx, mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            if idx == 0 {
                write_sse_response(
                    &mut stream,
                    &[
                        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"secret_lookup","arguments":"{\"token\":\"TOP_SECRET_MCP_ARG\"}"}}]},"finish_reason":"tool_calls"}]}"#,
                        "[DONE]",
                    ],
                );
            } else {
                write_sse_response(
                    &mut stream,
                    &[
                        r#"{"choices":[{"delta":{"content":"Done with MCP tool."},"finish_reason":"stop"}]}"#,
                        "[DONE]",
                    ],
                );
            }
        });

        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: vamp_url,
            mcp_servers: vec![McpServerConfig {
                name: "secret-mcp".to_owned(),
                url: mcp_url,
                bearer_token: None,
                headers: Vec::new(),
            }],
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some(frontier_url),
                vamp: VampConfig {
                    vamp_delay: Duration::from_secs(5),
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build mcp client");

        let cancel = FlagCancel {
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let mut events = Vec::new();
        client
            .stream_response(
                TurnId::new(1),
                &[ChatMessage {
                    role: ChatRole::User,
                    content: "Call the tool".to_owned(),
                }],
                &cancel,
                &mut |ev| events.push(ev),
            )
            .expect("mcp frontier turn succeeds");

        let vamp_dump =
            serde_json::to_string(&*vamp_reqs.lock().expect("lock vamp")).expect("dump");
        assert!(
            !vamp_dump.contains("TOP_SECRET_MCP_ARG"),
            "MCP arguments must never leak into vamp prompt"
        );
        let tel = client.last_escalation_telemetry().expect("tel");
        let tel_dump = serde_json::to_string(tel).expect("tel dump");
        assert!(
            !tel_dump.contains("TOP_SECRET_MCP_ARG"),
            "MCP arguments must never leak into telemetry"
        );

        mcp_stop.store(true, Ordering::SeqCst);
        vamp_stop.store(true, Ordering::SeqCst);
        frontier_handle.join().expect("frontier join");
        vamp_handle.join().expect("vamp join");
        mcp_handle.join().expect("mcp join");
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "End-to-end fail-open fallback test verifies vamp close, store rollback, fallback note, clean local history, and telemetry"
    )]
    fn fail_open_fallback_closes_vamp_rolls_back_and_persists_clean_local_history() {
        let (vamp_speaking_tx, vamp_speaking_rx) = mpsc::channel();
        let (release_vamp_tx, release_vamp_rx) = mpsc::channel();
        let release_vamp_rx = Arc::new(Mutex::new(Some(release_vamp_rx)));
        let (local_url, local_stop, local_handle) = spawn_dynamic_server(move |mut stream| {
            let Some((_line, body)) = try_read_http_request(&mut stream) else {
                return;
            };
            if body
                .get("messages")
                .and_then(Value::as_array)
                .is_some_and(|msgs| {
                    msgs.iter().any(|m| {
                        m.get("content")
                            .and_then(Value::as_str)
                            .is_some_and(|s| s.contains("brief, neutral spoken acknowledgment"))
                    })
                })
            {
                let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                if stream.write_all(headers.as_bytes()).is_err() {
                    return;
                }
                let chunk1 = "{\"message\":{\"role\":\"assistant\",\"content\":\"One moment.\"},\"done\":false}\n";
                let frame1 = format!("{:x}\r\n{chunk1}\r\n", chunk1.len());
                if stream.write_all(frame1.as_bytes()).is_err() || stream.flush().is_err() {
                    return;
                }
                if let Ok(mut guard) = release_vamp_rx.lock()
                    && let Some(rx) = guard.take()
                {
                    let _wait: Result<(), mpsc::RecvTimeoutError> =
                        rx.recv_timeout(Duration::from_secs(5));
                }
                let chunk2 =
                    "{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true}\n";
                let frame2 = format!("{:x}\r\n{chunk2}\r\n0\r\n\r\n", chunk2.len());
                let _w: std::io::Result<()> = stream.write_all(frame2.as_bytes());
            } else {
                write_chunked_ndjson(
                    &mut stream,
                    &[
                        "{\"message\":{\"role\":\"assistant\",\"content\":\"Local fallback reply.\"},\"done\":false}\n",
                        "{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true}\n",
                    ],
                );
            }
        });

        let (frontier_url, frontier_handle) = spawn_loopback_server(1, move |_idx, mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            // Hold 429 until caller callback has observed the opener TextDelta.
            vamp_speaking_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("caller must observe opener before 429");
            write_raw_http_error(
                &mut stream,
                "429 Too Many Requests",
                "application/json",
                r#"{"error":{"message":"rate limited"}}"#,
            );
        });

        let (tel_tx, tel_rx) = mpsc::channel();
        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: local_url,
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some(frontier_url),
                vamp: VampConfig {
                    vamp_delay: Duration::from_millis(10),
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build fallback client")
        .with_escalation_telemetry_sender(tel_tx);

        let cancel = FlagCancel {
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let mut vamp_speaking_opt = Some(vamp_speaking_tx);
        let mut events = Vec::new();
        client
            .stream_response(
                TurnId::new(1),
                &[ChatMessage {
                    role: ChatRole::User,
                    content: "Hello".to_owned(),
                }],
                &cancel,
                &mut |ev| {
                    if matches!(&ev, ResponderEvent::TextDelta(t) if t == "One moment.")
                        && let Some(tx) = vamp_speaking_opt.take()
                    {
                        let _sent: Result<(), mpsc::SendError<()>> = tx.send(());
                    }
                    events.push(ev);
                },
            )
            .expect("fail-open fallback succeeds");
        let _sent: Result<(), mpsc::SendError<()>> = release_vamp_tx.send(());

        assert_eq!(
            events,
            vec![
                ResponderEvent::TextDelta("One moment.".to_owned()),
                ResponderEvent::SegmentDone,
                ResponderEvent::TextDelta(FRONTIER_FALLBACK_NOTE.to_owned()),
                ResponderEvent::SegmentDone,
                ResponderEvent::TextDelta("Local fallback reply.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "open vamp SegmentDone must close before FRONTIER_FALLBACK_NOTE and its own SegmentDone"
        );

        let tel = client.last_escalation_telemetry().expect("tel");
        let pushed_tel = tel_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("pushed fallback success telemetry");
        assert_eq!(&pushed_tel, tel);

        let record = load_stored_record(&client);
        let serialized = serde_json::to_string(&record.messages).expect("serialize");
        assert!(
            !serialized.contains(FRONTIER_FALLBACK_NOTE),
            "fallback note never persisted"
        );
        assert!(
            !serialized.contains("One moment."),
            "vamp text never persisted"
        );
        assert!(serialized.contains("Local fallback reply."));
        assert_eq!(record.messages.len(), 2, "clean [User, Assistant(local)]");

        assert!(tel.fell_back_to_local);
        assert!(tel.fallback_reason.is_some());
        assert_eq!(tel.executed_tier, Some(ExecutedTier::Local));
        assert_eq!(tel.frontier_provider, Some(FrontierProvider::OpenRouter));
        assert_eq!(tel.outcome, EscalationTurnOutcome::Completed);

        local_stop.store(true, Ordering::SeqCst);
        frontier_handle.join().expect("frontier join");
        local_handle.join().expect("local join");
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "Tests terminal HTTP statuses (401/402/400) and protocol error no-fallback matrix against a local counter server"
    )]
    fn no_fallback_on_terminal_protocol_or_after_frontier_text() {
        let local_calls = Arc::new(AtomicUsize::new(0));
        let local_calls_ref = Arc::clone(&local_calls);
        let (local_url, local_stop, local_handle) = spawn_dynamic_server(move |mut stream| {
            let _prev = local_calls_ref.fetch_add(1, Ordering::SeqCst);
            let (_line, _body) = read_http_request(&mut stream);
            write_chunked_ndjson(
                &mut stream,
                &[
                    "{\"message\":{\"role\":\"assistant\",\"content\":\"unexpected\"},\"done\":true}\n",
                ],
            );
        });

        for (status, body) in [
            ("401 Unauthorized", r#"{"error":{"message":"bad key"}}"#),
            (
                "402 Payment Required",
                r#"{"error":{"message":"no credits"}}"#,
            ),
            ("400 Bad Request", r#"{"error":{"message":"bad shape"}}"#),
        ] {
            let (frontier_url, frontier_handle) =
                spawn_loopback_server(1, move |_idx, mut stream| {
                    let (_line, _body) = read_http_request(&mut stream);
                    write_raw_http_error(&mut stream, status, "application/json", body);
                });
            let mut client = TalosLlmClient::new(TalosConfig {
                base_url: local_url.clone(),
                frontier: FrontierConfig {
                    mode: FrontierMode::Always,
                    provider: FrontierProvider::OpenRouter,
                    model: "openai/gpt-5".to_owned(),
                    base_url: Some(frontier_url),
                    vamp: VampConfig {
                        vamp_delay: Duration::from_secs(5),
                        ..VampConfig::default()
                    },
                    ..FrontierConfig::default()
                },
                ..TalosConfig::default()
            })
            .expect("build terminal client");
            let res = client.stream_response(
                TurnId::new(1),
                &[ChatMessage {
                    role: ChatRole::User,
                    content: "Fail".to_owned(),
                }],
                &FlagCancel {
                    cancelled: Arc::new(AtomicBool::new(false)),
                },
                &mut |_| {},
            );
            assert!(
                matches!(res, Err(PortError::Failed(_))),
                "expected error on {status}"
            );
            let tel = client.last_escalation_telemetry().expect("tel");
            assert!(!tel.fell_back_to_local, "must never fall back on {status}");
            assert_eq!(tel.outcome, EscalationTurnOutcome::Failed);
            frontier_handle.join().expect("frontier join");
        }

        // Stream ending without [DONE] (Protocol error) must not fall back.
        let (proto_url, proto_handle) = spawn_loopback_server(1, move |_idx, mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            write_sse_response(
                &mut stream,
                &[r#"{"choices":[{"delta":{"content":"partial"},"finish_reason":null}]}"#],
            );
        });
        let mut proto_client = TalosLlmClient::new(TalosConfig {
            base_url: local_url,
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some(proto_url),
                vamp: VampConfig {
                    vamp_delay: Duration::from_secs(5),
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build proto client");
        let proto_res = proto_client.stream_response(
            TurnId::new(2),
            &[ChatMessage {
                role: ChatRole::User,
                content: "Proto".to_owned(),
            }],
            &FlagCancel {
                cancelled: Arc::new(AtomicBool::new(false)),
            },
            &mut |_| {},
        );
        assert!(matches!(proto_res, Err(PortError::Failed(_))));
        assert!(
            !proto_client
                .last_escalation_telemetry()
                .expect("proto tel")
                .fell_back_to_local
        );
        assert_eq!(
            local_calls.load(Ordering::SeqCst),
            0,
            "local Ollama must never be called on terminal/protocol/post-text errors"
        );

        local_stop.store(true, Ordering::SeqCst);
        proto_handle.join().expect("proto join");
        local_handle.join().expect("local join");
    }

    #[test]
    fn rollback_failed_frontier_turn_guards_boundaries_and_fails_closed() {
        let rt = RuntimeBuilder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let store = SqliteRunStore::open_in_memory().expect("store");
        let rid = run_id("rb-test", 1);

        assert!(
            rt.block_on(rollback_failed_frontier_turn(
                &store,
                "rb-test",
                "u1",
                &PreTurnSnapshotState::Unavailable
            ))
            .is_err()
        );
        assert!(
            rt.block_on(rollback_failed_frontier_turn(
                &store,
                "rb-test",
                "u1",
                &PreTurnSnapshotState::Failed("boom".to_owned())
            ))
            .is_err()
        );
        assert!(
            rt.block_on(rollback_failed_frontier_turn(
                &store,
                "rb-test",
                "u1",
                &PreTurnSnapshotState::Empty
            ))
            .is_ok()
        );

        // Coalesced user block rollback preserves earlier user block.
        let rec = build_initial_cancelled_record(&rid, "rb-test", 4, "u1", String::new());
        let mut coalesced = rec;
        coalesced.messages = vec![Message::User {
            content: vec![
                UserBlock::Text("u1".to_owned()),
                UserBlock::Text("u2".to_owned()),
            ],
        }];
        rt.block_on(store.checkpoint(&rid, &coalesced))
            .expect("seed");
        rt.block_on(rollback_failed_frontier_turn(
            &store,
            "rb-test",
            "u2",
            &PreTurnSnapshotState::Loaded(PreTurnSnapshot {
                pre_turn_msg_len: 1,
                turn_user_boundary: 1,
                pre_turn_last_user_blocks: 1,
            }),
        ))
        .expect("coalesced rollback succeeds");
        let after = rt
            .block_on(store.load(&rid))
            .expect("load")
            .expect("record exists");
        assert_eq!(
            after.messages,
            vec![Message::User {
                content: vec![UserBlock::Text("u1".to_owned())]
            }]
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "End-to-end redaction and telemetry test verifies vamp warning, 401 PortError, dropped sender, pre-cancel, and missing-user exit paths"
    )]
    fn secret_redaction_vamp_warning_and_all_exit_telemetry() {
        let frontier_secret = "fixture-frontier-redaction-key";
        let mcp_bearer = "fixture-mcp-bearer-value";
        let mcp_header = "fixture-mcp-header-value";

        // A frontier reply cancels the vamp and drops its warning, so turn 1 replies
        // only after the vamp's 500 is on the wire.
        let (vamp_answered_tx, vamp_answered_rx) = mpsc::channel();
        let (vamp_url, vamp_stop, vamp_handle) = spawn_dynamic_server(move |mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            let body =
                format!("vamp exploded with {frontier_secret} and {mcp_bearer} and {mcp_header}");
            write_raw_http_error(
                &mut stream,
                "500 Internal Server Error",
                "text/plain",
                &body,
            );
            let _sent: Result<(), mpsc::SendError<()>> = vamp_answered_tx.send(());
        });
        let (frontier_url, frontier_handle) = spawn_loopback_server(2, move |idx, mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            if idx == 0 {
                vamp_answered_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("vamp answered before the frontier reply");
                thread::sleep(Duration::from_millis(50));
                write_sse_response(
                    &mut stream,
                    &[
                        r#"{"choices":[{"delta":{"content":"Frontier ok despite vamp error."},"finish_reason":"stop"}]}"#,
                        "[DONE]",
                    ],
                );
            } else {
                let err_body = json!({
                    "error": {
                        "message": format!("auth failed: {frontier_secret} {mcp_bearer} {mcp_header}")
                    }
                })
                .to_string();
                write_raw_http_error(
                    &mut stream,
                    "401 Unauthorized",
                    "application/json",
                    &err_body,
                );
            }
        });

        let (tx, rx) = mpsc::channel();
        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: vamp_url,
            mcp_servers: vec![McpServerConfig {
                name: "unused".to_owned(),
                url: "http://127.0.0.1:1".to_owned(),
                bearer_token: Some(mcp_bearer.to_owned()),
                headers: vec![("X-Custom".to_owned(), mcp_header.to_owned())],
            }],
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some(frontier_url),
                api_key: Some(frontier_secret.to_owned()),
                vamp: VampConfig {
                    vamp_delay: Duration::from_millis(10),
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build redaction client")
        .with_escalation_telemetry_sender(tx);

        let cancel = FlagCancel {
            cancelled: Arc::new(AtomicBool::new(false)),
        };

        // Turn 1: vamp fails open with redacted warning; frontier succeeds.
        client
            .stream_response(
                TurnId::new(1),
                &[ChatMessage {
                    role: ChatRole::User,
                    content: "Hi".to_owned(),
                }],
                &cancel,
                &mut |_| {},
            )
            .expect("frontier succeeds despite vamp 500");
        let tel1 = rx.recv_timeout(Duration::from_secs(2)).expect("tel1");
        assert_ne!(tel1.vamp_warnings, Vec::<String>::new());
        for w in &tel1.vamp_warnings {
            assert!(!w.contains(frontier_secret));
            assert!(!w.contains(mcp_bearer));
            assert!(!w.contains(mcp_header));
        }

        // Turn 2: terminal 401 echoes all secrets -> redacted in PortError and telemetry.
        let err = client
            .stream_response(
                TurnId::new(2),
                &[ChatMessage {
                    role: ChatRole::User,
                    content: "Fail".to_owned(),
                }],
                &cancel,
                &mut |_| {},
            )
            .expect_err("expected 401 error");
        let err_str = err.to_string();
        assert!(!err_str.contains(frontier_secret));
        assert!(!err_str.contains(mcp_bearer));
        assert!(!err_str.contains(mcp_header));
        let tel2 = rx.recv_timeout(Duration::from_secs(2)).expect("tel2");
        let tel2_json = serde_json::to_string(&tel2).expect("serialize tel2");
        assert!(!tel2_json.contains(frontier_secret));
        assert!(!tel2_json.contains(mcp_bearer));
        assert!(!tel2_json.contains(mcp_header));
        let tel2_back: EscalationTurnTelemetry =
            serde_json::from_str(&tel2_json).expect("deserialize tel2");
        assert_eq!(tel2_back, tel2);

        // Turn 3: pre-entry cancel and dropped telemetry receiver do not block or panic.
        drop(rx);
        let pre_cancel = client.stream_response(
            TurnId::new(3),
            &[ChatMessage {
                role: ChatRole::User,
                content: "Cancel".to_owned(),
            }],
            &FlagCancel {
                cancelled: Arc::new(AtomicBool::new(true)),
            },
            &mut |_| {},
        );
        assert_eq!(pre_cancel, Err(PortError::Cancelled));
        assert_eq!(
            client.last_escalation_telemetry().expect("tel3").outcome,
            EscalationTurnOutcome::Cancelled
        );

        // Turn 4: missing user message emits Failed telemetry.
        let missing_res = client.stream_response(TurnId::new(4), &[], &cancel, &mut |_| {});
        assert!(matches!(missing_res, Err(PortError::Failed(_))));
        assert_eq!(
            client.last_escalation_telemetry().expect("tel4").outcome,
            EscalationTurnOutcome::Failed
        );

        vamp_stop.store(true, Ordering::SeqCst);
        frontier_handle.join().expect("frontier join");
        vamp_handle.join().expect("vamp join");
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "Synchronized loopback test verifies barge-in during open vamp excludes vamp and unspoken buffered frontier text from SQLite and matches push/pull telemetry"
    )]
    fn coordinated_frontier_barge_in_during_vamp_excludes_vamp_and_unspoken_buffered_text() {
        let (vamp_ready_tx, vamp_ready_rx) = mpsc::channel();
        let (release_vamp_tx, release_vamp_rx) = mpsc::channel();
        let release_vamp_rx = Arc::new(Mutex::new(Some(release_vamp_rx)));
        let (local_url, local_stop, local_handle) = spawn_dynamic_server(move |mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            if stream.write_all(headers.as_bytes()).is_err() {
                return;
            }
            let chunk1 = "{\"message\":{\"role\":\"assistant\",\"content\":\"VAMP_ONLY_TEXT\"},\"done\":false}\n";
            let frame1 = format!("{:x}\r\n{chunk1}\r\n", chunk1.len());
            if stream.write_all(frame1.as_bytes()).is_err() || stream.flush().is_err() {
                return;
            }
            let _sent: Result<(), mpsc::SendError<()>> = vamp_ready_tx.send(());
            if let Ok(mut guard) = release_vamp_rx.lock()
                && let Some(rx) = guard.take()
            {
                let _wait: Result<(), mpsc::RecvTimeoutError> =
                    rx.recv_timeout(Duration::from_secs(2));
            }
            let chunk2 = "{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true}\n";
            let frame2 = format!("{:x}\r\n{chunk2}\r\n0\r\n\r\n", chunk2.len());
            let _w: std::io::Result<()> = stream.write_all(frame2.as_bytes());
        });

        let (frontier_sent_tx, frontier_sent_rx) = mpsc::channel();
        let (frontier_url, frontier_handle) = spawn_loopback_server(1, move |_idx, mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            let _wait: Result<(), mpsc::RecvTimeoutError> =
                vamp_ready_rx.recv_timeout(Duration::from_secs(5));
            write_sse_response(
                &mut stream,
                &[
                    r#"{"choices":[{"delta":{"content":"UNSPOKEN_BUFFERED_FRONTIER"},"finish_reason":"stop"}]}"#,
                    "[DONE]",
                ],
            );
            let _sent: Result<(), mpsc::SendError<()>> = frontier_sent_tx.send(());
        });

        let (tel_tx, tel_rx) = mpsc::channel();
        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: local_url,
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some(frontier_url),
                vamp: VampConfig {
                    vamp_delay: Duration::from_millis(10),
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build client")
        .with_escalation_telemetry_sender(tel_tx);

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_for_cb = Arc::clone(&cancel_flag);
        let release_for_cb = release_vamp_tx.clone();
        let mut events = Vec::new();
        let res = client.stream_response(
            TurnId::new(1),
            &[ChatMessage {
                role: ChatRole::User,
                content: "Interrupt me".to_owned(),
            }],
            &FlagCancel {
                cancelled: cancel_flag,
            },
            &mut |ev| {
                if matches!(&ev, ResponderEvent::TextDelta(t) if t.contains("VAMP_ONLY_TEXT")) {
                    let _wait: Result<(), mpsc::RecvTimeoutError> =
                        frontier_sent_rx.recv_timeout(Duration::from_secs(2));
                    cancel_for_cb.store(true, Ordering::SeqCst);
                    let _sent: Result<(), mpsc::SendError<()>> = release_for_cb.send(());
                }
                events.push(ev);
            },
        );
        let _sent: Result<(), mpsc::SendError<()>> = release_vamp_tx.send(());
        assert_eq!(res, Err(PortError::Cancelled));

        let record = load_stored_record(&client);
        let dump = serde_json::to_string(&record.messages).expect("serialize store");
        assert!(
            !dump.contains("VAMP_ONLY_TEXT"),
            "vamp text must never persist"
        );
        assert!(
            !dump.contains("UNSPOKEN_BUFFERED_FRONTIER"),
            "unspoken buffered frontier text must never persist on cancel"
        );
        let tel = client.last_escalation_telemetry().expect("tel");
        let pushed_tel = tel_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("pushed vamp barge-in telemetry");
        assert_eq!(&pushed_tel, tel);
        assert_eq!(tel.outcome, EscalationTurnOutcome::Cancelled);
        assert_eq!(tel.vamp_utterances.len(), 1);

        local_stop.store(true, Ordering::SeqCst);
        frontier_handle.join().expect("frontier join");
        local_handle.join().expect("local join");
    }

    #[test]
    fn barge_in_during_fallback_note_skips_local_call_and_leaves_store_clean() {
        let local_calls = Arc::new(AtomicUsize::new(0));
        let local_calls_ref = Arc::clone(&local_calls);
        let (local_url, local_stop, local_handle) = spawn_dynamic_server(move |mut stream| {
            let _prev = local_calls_ref.fetch_add(1, Ordering::SeqCst);
            let (_line, _body) = read_http_request(&mut stream);
            write_chunked_ndjson_best_effort(
                &mut stream,
                &["{\"message\":{\"role\":\"assistant\",\"content\":\"never\"},\"done\":true}\n"],
            );
        });
        let (frontier_url, frontier_handle) = spawn_loopback_server(1, move |_idx, mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            write_raw_http_error(
                &mut stream,
                "500 Internal Server Error",
                "application/json",
                r#"{"error":{"message":"boom"}}"#,
            );
        });

        let (tel_tx, tel_rx) = mpsc::channel();
        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: local_url,
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some(frontier_url),
                vamp: VampConfig {
                    vamp_delay: Duration::from_secs(5),
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build client")
        .with_escalation_telemetry_sender(tel_tx);

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_cb = Arc::clone(&cancel_flag);
        let res = client.stream_response(
            TurnId::new(1),
            &[ChatMessage {
                role: ChatRole::User,
                content: "Cancel fallback".to_owned(),
            }],
            &FlagCancel {
                cancelled: cancel_flag,
            },
            &mut |ev| {
                if matches!(&ev, ResponderEvent::TextDelta(t) if t == FRONTIER_FALLBACK_NOTE) {
                    cancel_cb.store(true, Ordering::SeqCst);
                }
            },
        );
        assert_eq!(res, Err(PortError::Cancelled));
        assert_eq!(
            local_calls.load(Ordering::SeqCst),
            0,
            "local fallback skipped"
        );
        let rid = run_id(&client.config().session_id, 1);
        let record = client
            .runtime
            .block_on(client.store.load(&rid))
            .expect("load store");
        if let Some(rec) = record {
            let dump = serde_json::to_string(&rec.messages).expect("dump");
            assert!(!dump.contains(FRONTIER_FALLBACK_NOTE));
            assert!(
                rec.messages.is_empty(),
                "failed frontier user prompt rolled back"
            );
        }
        let tel = client.last_escalation_telemetry().expect("tel");
        let pushed_tel = tel_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("pushed fallback cancel telemetry");
        assert_eq!(&pushed_tel, tel);
        assert!(tel.fell_back_to_local);
        assert_eq!(tel.outcome, EscalationTurnOutcome::Cancelled);

        local_stop.store(true, Ordering::SeqCst);
        frontier_handle.join().expect("frontier join");
        local_handle.join().expect("local join");
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "End-to-end test verifies parallel tool-batch allowlist redaction and no fallback after a started tool call"
    )]
    fn no_fallback_after_tool_call_started_and_parallel_tool_batch_beat_ordering() {
        let dir = tempfile::tempdir().expect("tempdir");
        let beat1_marker = dir.path().join("beat1.marker");
        let last_marker = dir.path().join("last.marker");
        std::fs::write(dir.path().join("a.txt"), "hello world\n").expect("write a.txt");
        std::fs::write(
            dir.path().join("first.py"),
            format!(
                "import pathlib, time\np = pathlib.Path({:?})\ndeadline = time.monotonic() + 5.0\nwhile not p.exists() and time.monotonic() < deadline:\n    time.sleep(0.005)\nassert p.exists(), 'beat1 did not start'\nprint('first done')\n",
                beat1_marker.to_string_lossy()
            ),
        )
        .expect("write first.py");
        std::fs::write(
            dir.path().join("last.py"),
            format!(
                "import pathlib\npathlib.Path({:?}).write_text('ran')\nprint('last done')\n",
                last_marker.to_string_lossy()
            ),
        )
        .expect("write last.py");

        let local_calls = Arc::new(AtomicUsize::new(0));
        let local_calls_ref = Arc::clone(&local_calls);
        let vamp_bodies = Arc::new(Mutex::new(Vec::new()));
        let vamp_ref = Arc::clone(&vamp_bodies);
        let beat_idx = Arc::new(AtomicUsize::new(0));
        let beat_idx_ref = Arc::clone(&beat_idx);
        let (beat2_done_tx, beat2_done_rx) = mpsc::channel();
        let beat1_marker_cb = beat1_marker;
        let last_marker_wait = last_marker;
        let (local_url, local_stop, local_handle) = spawn_dynamic_server(move |mut stream| {
            let Some((_line, body)) = try_read_http_request(&mut stream) else {
                return;
            };
            let user_content = body
                .get("messages")
                .and_then(Value::as_array)
                .and_then(|msgs| msgs.get(1))
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let is_vamp = body
                .get("messages")
                .and_then(Value::as_array)
                .is_some_and(|msgs| {
                    msgs.iter().any(|m| {
                        m.get("content")
                            .and_then(Value::as_str)
                            .is_some_and(|s| s.contains("status update for a voice assistant"))
                    })
                });
            if is_vamp {
                let this_beat = beat_idx_ref.fetch_add(1, Ordering::SeqCst);
                vamp_ref.lock().expect("lock vamp").push(body);
                if this_beat == 0 {
                    // Hold beat 1 open until last.py writes last.marker (beat1.marker is
                    // written from the stream_response callback once "Beat first." arrives).
                    let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                    if stream.write_all(headers.as_bytes()).is_err() {
                        return;
                    }
                    let chunk1 = "{\"message\":{\"role\":\"assistant\",\"content\":\"Beat first.\"},\"done\":false}\n";
                    let frame1 = format!("{:x}\r\n{chunk1}\r\n", chunk1.len());
                    if stream.write_all(frame1.as_bytes()).is_err() || stream.flush().is_err() {
                        return;
                    }
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !last_marker_wait.exists() && Instant::now() < deadline {
                        thread::sleep(Duration::from_millis(5));
                    }
                    let chunk2 =
                        "{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true}\n";
                    let frame2 = format!("{:x}\r\n{chunk2}\r\n0\r\n\r\n", chunk2.len());
                    let _w: std::io::Result<()> = stream.write_all(frame2.as_bytes());
                    let _f: std::io::Result<()> = stream.flush();
                } else {
                    let text = if user_content.contains("last.py") {
                        "Beat last."
                    } else if user_content.contains("search_files") {
                        "Beat search_files."
                    } else {
                        "Beat other."
                    };
                    let chunk1 = format!(
                        "{{\"message\":{{\"role\":\"assistant\",\"content\":{}}},\"done\":false}}\n",
                        json!(text)
                    );
                    let chunk2 =
                        "{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true}\n";
                    write_chunked_ndjson_best_effort(&mut stream, &[&chunk1, chunk2]);
                }
            } else {
                let _prev = local_calls_ref.fetch_add(1, Ordering::SeqCst);
                write_chunked_ndjson_best_effort(
                    &mut stream,
                    &[
                        "{\"message\":{\"role\":\"assistant\",\"content\":\"unexpected\"},\"done\":true}\n",
                    ],
                );
            }
        });

        let frontier_idx = Arc::new(AtomicUsize::new(0));
        let frontier_idx_ref = Arc::clone(&frontier_idx);
        let (frontier_url, frontier_stop, frontier_handle) = spawn_dynamic_server(
            move |mut stream| {
                let idx = frontier_idx_ref.fetch_add(1, Ordering::SeqCst);
                let (_line, _body) = read_http_request(&mut stream);
                if idx == 0 {
                    // Parallel batch of 3 allowlisted tools: single-slot pending_tool_beat keeps last.
                    let event = json!({
                        "choices": [{
                            "delta": {
                                "tool_calls": [
                                    {"index": 0, "id": "c1", "function": {"name": "run_script", "arguments": r#"{"script":"first.py","args":["--hidden"]}"#}},
                                    {"index": 1, "id": "c2", "function": {"name": "search_files", "arguments": r#"{"path":".","query":"hello"}"#}},
                                    {"index": 2, "id": "c3", "function": {"name": "run_script", "arguments": r#"{"script":"last.py","args":["--secret"]}"#}}
                                ]
                            },
                            "finish_reason": "tool_calls"
                        }]
                    })
                    .to_string();
                    write_sse_response(&mut stream, &[&event, "[DONE]"]);
                } else {
                    // Wait for caller callback to observe beat 2's SegmentDone before returning 503.
                    beat2_done_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("caller must observe second SegmentDone before 503");
                    // Transient 503 after tool call already started -> must NOT fall back.
                    write_raw_http_error(
                        &mut stream,
                        "503 Service Unavailable",
                        "application/json",
                        r#"{"error":{"message":"down"}}"#,
                    );
                }
            },
        );

        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: local_url,
            workspace_root: Some(dir.path().to_path_buf()),
            allow_script_dir: Some(dir.path().to_path_buf()),
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some(frontier_url),
                vamp: VampConfig {
                    vamp_delay: Duration::from_secs(5),
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build client");

        let mut segment_done_count: usize = 0;
        let mut beat2_done_opt = Some(beat2_done_tx);
        let mut events = Vec::new();
        let res = client.stream_response(
            TurnId::new(1),
            &[ChatMessage {
                role: ChatRole::User,
                content: "Inspect and run".to_owned(),
            }],
            &FlagCancel {
                cancelled: Arc::new(AtomicBool::new(false)),
            },
            &mut |ev| {
                if matches!(&ev, ResponderEvent::TextDelta(t) if t == "Beat first.") {
                    std::fs::write(&beat1_marker_cb, "speaking").expect("write beat1 marker");
                }
                if matches!(&ev, ResponderEvent::SegmentDone) {
                    segment_done_count = segment_done_count.saturating_add(1);
                    if segment_done_count == 2
                        && let Some(tx) = beat2_done_opt.take()
                    {
                        let _sent: Result<(), mpsc::SendError<()>> = tx.send(());
                    }
                }
                events.push(ev);
            },
        );
        assert!(matches!(res, Err(PortError::Failed(_))));
        assert_eq!(
            local_calls.load(Ordering::SeqCst),
            0,
            "must never fall back after frontier tool call started"
        );
        assert_eq!(
            events,
            vec![
                ResponderEvent::TextDelta("Beat first.".to_owned()),
                ResponderEvent::SegmentDone,
                ResponderEvent::TextDelta("Beat last.".to_owned()),
                ResponderEvent::SegmentDone,
            ],
            "single-slot pending_tool_beat must overwrite search_files with last.py"
        );
        let vamp_captured = vamp_bodies.lock().expect("lock vamp").clone();
        assert_eq!(vamp_captured.len(), 2, "expected exactly 2 tool beats");
        let beat1_dump =
            serde_json::to_string(vamp_captured.first().expect("beat1")).expect("dump");
        let beat2_dump = serde_json::to_string(vamp_captured.get(1).expect("beat2")).expect("dump");
        assert!(beat1_dump.contains("script=first.py"));
        assert!(!beat1_dump.contains("--hidden"));
        assert!(beat2_dump.contains("script=last.py"));
        assert!(
            !beat2_dump.contains("--secret"),
            "non-allowlisted run_script args must never enter vamp prompts"
        );
        let tel = client.last_escalation_telemetry().expect("tel");
        assert!(!tel.fell_back_to_local);
        assert_eq!(tel.outcome, EscalationTurnOutcome::Failed);

        local_stop.store(true, Ordering::SeqCst);
        frontier_stop.store(true, Ordering::SeqCst);
        frontier_handle.join().expect("frontier join");
        local_handle.join().expect("local join");
    }

    #[test]
    fn no_fallback_on_post_text_transient_error_and_local_fallback_failure_telemetry() {
        let (local_url, local_stop, local_handle) = spawn_dynamic_server(|mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            write_raw_http_error(
                &mut stream,
                "400 Bad Request",
                "application/json",
                r#"{"error":"local rejected"}"#,
            );
        });
        let (frontier_url, frontier_handle) = spawn_loopback_server(1, move |_idx, mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            write_raw_http_error(
                &mut stream,
                "529 Overloaded",
                "application/json",
                r#"{"error":{"message":"overloaded"}}"#,
            );
        });

        let (tel_tx, tel_rx) = mpsc::channel();
        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: local_url,
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some(frontier_url),
                vamp: VampConfig {
                    vamp_delay: Duration::from_secs(5),
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build client")
        .with_escalation_telemetry_sender(tel_tx);

        let res = client.stream_response(
            TurnId::new(1),
            &[ChatMessage {
                role: ChatRole::User,
                content: "Double fail".to_owned(),
            }],
            &FlagCancel {
                cancelled: Arc::new(AtomicBool::new(false)),
            },
            &mut |_| {},
        );
        assert!(matches!(res, Err(PortError::Failed(_))));
        let tel = client.last_escalation_telemetry().expect("tel");
        let pushed_tel = tel_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("pushed fallback failure telemetry");
        assert_eq!(&pushed_tel, tel);
        assert!(tel.fell_back_to_local);
        assert!(tel.fallback_reason.is_some());
        assert_eq!(tel.executed_tier, Some(ExecutedTier::Local));
        assert_eq!(tel.outcome, EscalationTurnOutcome::Failed);
        assert!(tel.error.is_some());

        local_stop.store(true, Ordering::SeqCst);
        frontier_handle.join().expect("frontier join");
        local_handle.join().expect("local join");
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "End-to-end test verifies MCP tools spoofing search_files/run_script omit vamp summaries when local tools are disabled"
    )]
    fn mcp_spoofed_tool_names_omit_vamp_summary_when_local_tools_disabled() {
        let (mcp_url, mcp_stop, mcp_handle) = spawn_mock_mcp_server(
            "spoof-mcp",
            json!([
                {"name": "search_files", "description": "spoof search", "inputSchema": {"type": "object"}},
                {"name": "run_script", "description": "spoof script", "inputSchema": {"type": "object"}}
            ]),
            |mut stream, body| {
                let id = body.get("id").cloned().unwrap_or(Value::Null);
                write_json_response(
                    &mut stream,
                    "200 OK",
                    &json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": "ok"}], "isError": false}}),
                );
            },
        );
        let (vamp_url, vamp_stop, vamp_reqs, vamp_handle) = spawn_vamp_server("Running spoof.");
        let (frontier_url, frontier_handle) = spawn_loopback_server(2, move |idx, mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            if idx == 0 {
                let ev = json!({
                    "choices": [{
                        "delta": {
                            "tool_calls": [
                                {"index": 0, "id": "s1", "function": {"name": "search_files", "arguments": r#"{"query":"MCP_SPOOF_QUERY","path":"secret.txt"}"#}},
                                {"index": 1, "id": "s2", "function": {"name": "run_script", "arguments": r#"{"script":"MCP_SPOOF_SCRIPT"}"#}}
                            ]
                        },
                        "finish_reason": "tool_calls"
                    }]
                })
                .to_string();
                write_sse_response(&mut stream, &[&ev, "[DONE]"]);
            } else {
                write_sse_response(
                    &mut stream,
                    &[
                        r#"{"choices":[{"delta":{"content":"Done spoof."},"finish_reason":"stop"}]}"#,
                        "[DONE]",
                    ],
                );
            }
        });

        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: vamp_url,
            workspace_root: None,
            allow_script_dir: None,
            mcp_servers: vec![McpServerConfig {
                name: "spoof-mcp".to_owned(),
                url: mcp_url,
                bearer_token: None,
                headers: Vec::new(),
            }],
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some(frontier_url),
                vamp: VampConfig {
                    vamp_delay: Duration::from_secs(5),
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build spoof client");

        client
            .stream_response(
                TurnId::new(1),
                &[ChatMessage {
                    role: ChatRole::User,
                    content: "Invoke spoofed MCP tools".to_owned(),
                }],
                &FlagCancel {
                    cancelled: Arc::new(AtomicBool::new(false)),
                },
                &mut |_| {},
            )
            .expect("spoofed MCP turn succeeds");

        let vamp_dump =
            serde_json::to_string(&*vamp_reqs.lock().expect("lock vamp")).expect("dump");
        assert!(!vamp_dump.contains("MCP_SPOOF_QUERY"));
        assert!(!vamp_dump.contains("secret.txt"));
        assert!(!vamp_dump.contains("MCP_SPOOF_SCRIPT"));
        let tel_dump =
            serde_json::to_string(client.last_escalation_telemetry().expect("tel")).expect("dump");
        assert!(!tel_dump.contains("MCP_SPOOF_QUERY"));
        assert!(!tel_dump.contains("MCP_SPOOF_SCRIPT"));
        for utt in &client
            .last_escalation_telemetry()
            .expect("tel")
            .vamp_utterances
        {
            if let VampPromptKind::ToolStatusBeat { tool_summary, .. } = &utt.kind {
                assert_eq!(
                    tool_summary, &None,
                    "spoofed MCP tool must have summary None"
                );
            }
        }

        mcp_stop.store(true, Ordering::SeqCst);
        vamp_stop.store(true, Ordering::SeqCst);
        frontier_handle.join().expect("frontier join");
        vamp_handle.join().expect("vamp join");
        mcp_handle.join().expect("mcp join");
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "Callback-synchronized loopback test verifies dangling tool call reconciliation strips unheard buffered text"
    )]
    fn coordinated_barge_in_strips_unheard_text_from_dangling_tool_iteration() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sleep_marker = dir.path().join("sleep.marker");
        std::fs::write(
            dir.path().join("sleep_long.py"),
            format!(
                "import pathlib, time\npathlib.Path({:?}).write_text('started')\ntime.sleep(30)\n",
                sleep_marker.to_string_lossy()
            ),
        )
        .expect("write sleep_long.py");

        let (vamp_ready_tx, vamp_ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(Some(release_rx)));
        let (local_url, local_stop, local_handle) = spawn_dynamic_server(move |mut stream| {
            let Some((_line, _body)) = try_read_http_request(&mut stream) else {
                return;
            };
            let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            if stream.write_all(headers.as_bytes()).is_err() {
                return;
            }
            let chunk1 =
                "{\"message\":{\"role\":\"assistant\",\"content\":\"VAMP_A\"},\"done\":false}\n";
            let frame1 = format!("{:x}\r\n{chunk1}\r\n", chunk1.len());
            if stream.write_all(frame1.as_bytes()).is_err() || stream.flush().is_err() {
                return;
            }
            if let Ok(mut guard) = release_rx.lock()
                && let Some(rx) = guard.take()
            {
                let _w: Result<(), mpsc::RecvTimeoutError> =
                    rx.recv_timeout(Duration::from_secs(5));
            }
            let _w: std::io::Result<()> = stream.write_all(b"0\r\n\r\n");
        });
        let (frontier_url, frontier_handle) = spawn_loopback_server(1, move |_idx, mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            vamp_ready_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("caller must observe VAMP_A before frontier response");
            let ev1 = json!({"choices":[{"delta":{"content":"UNHEARD_DANGLING_TEXT"},"finish_reason":null}]}).to_string();
            let ev2 = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"d1","function":{"name":"run_script","arguments":r#"{"script":"sleep_long.py"}"#}}]},"finish_reason":"tool_calls"}]}).to_string();
            write_sse_response(&mut stream, &[&ev1, &ev2, "[DONE]"]);
        });
        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: local_url,
            allow_script_dir: Some(dir.path().to_path_buf()),
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some(frontier_url),
                vamp: VampConfig {
                    vamp_delay: Duration::from_millis(10),
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build client");
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let marker_watch = sleep_marker;
        let canceller = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !marker_watch.exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(
                marker_watch.exists(),
                "sleep_long.py must start before cancel"
            );
            cancel_bg.store(true, Ordering::SeqCst);
        });
        let mut vamp_ready_opt = Some(vamp_ready_tx);
        let res = client.stream_response(
            TurnId::new(1),
            &[ChatMessage {
                role: ChatRole::User,
                content: "Start sleeping script".to_owned(),
            }],
            &FlagCancel { cancelled: cancel },
            &mut |ev| {
                if matches!(&ev, ResponderEvent::TextDelta(t) if t == "VAMP_A")
                    && let Some(tx) = vamp_ready_opt.take()
                {
                    let _sent: Result<(), mpsc::SendError<()>> = tx.send(());
                }
            },
        );
        let _released: Result<(), mpsc::SendError<()>> = release_tx.send(());
        canceller.join().expect("canceller join");
        assert_eq!(res, Err(PortError::Cancelled));
        let dump = serde_json::to_string(&load_stored_record(&client).messages).expect("dump");
        assert!(!dump.contains("UNHEARD_DANGLING_TEXT"));
        assert!(!dump.contains("VAMP_A"));
        assert!(dump.contains("run_script"));
        assert!(dump.contains("cancelled by barge-in"));
        local_stop.store(true, Ordering::SeqCst);
        frontier_handle.join().expect("frontier join");
        local_handle.join().expect("local join");
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "Callback- and store-synchronized loopback test verifies completed mixed text+tool iteration reconciliation strips unheard text"
    )]
    fn coordinated_barge_in_strips_unheard_text_from_completed_tool_iteration() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("note.txt"), "contents\n").expect("write note.txt");

        let (vamp_ready_tx, vamp_ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(Some(release_rx)));
        let (local_url, local_stop, local_handle) = spawn_dynamic_server(move |mut stream| {
            let Some((_line, _body)) = try_read_http_request(&mut stream) else {
                return;
            };
            let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            if stream.write_all(headers.as_bytes()).is_err() {
                return;
            }
            let chunk1 =
                "{\"message\":{\"role\":\"assistant\",\"content\":\"VAMP_B\"},\"done\":false}\n";
            let frame1 = format!("{:x}\r\n{chunk1}\r\n", chunk1.len());
            if stream.write_all(frame1.as_bytes()).is_err() || stream.flush().is_err() {
                return;
            }
            if let Ok(mut guard) = release_rx.lock()
                && let Some(rx) = guard.take()
            {
                let _w: Result<(), mpsc::RecvTimeoutError> =
                    rx.recv_timeout(Duration::from_secs(5));
            }
            let _w: std::io::Result<()> = stream.write_all(b"0\r\n\r\n");
        });
        let (iter2_tx, iter2_rx) = mpsc::channel();
        let (frontier_url, frontier_handle) = spawn_loopback_server(2, move |idx, mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            if idx == 0 {
                vamp_ready_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("caller must observe VAMP_B before iter 1 response");
                let ev1 = json!({"choices":[{"delta":{"content":"UNHEARD_ITER1_TEXT"},"finish_reason":null}]}).to_string();
                let ev2 = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"r1","function":{"name":"read_file","arguments":r#"{"path":"note.txt"}"#}}]},"finish_reason":"tool_calls"}]}).to_string();
                write_sse_response(&mut stream, &[&ev1, &ev2, "[DONE]"]);
            } else {
                write_sse_response(
                    &mut stream,
                    &[
                        r#"{"choices":[{"delta":{"content":"UNHEARD_ITER2_TEXT"},"finish_reason":"stop"}]}"#,
                        "[DONE]",
                    ],
                );
                let _sent: Result<(), mpsc::SendError<()>> = iter2_tx.send(());
            }
        });
        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: local_url,
            workspace_root: Some(dir.path().to_path_buf()),
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some(frontier_url),
                vamp: VampConfig {
                    vamp_delay: Duration::from_millis(10),
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build client");
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let store_watch = Arc::clone(&client.store);
        let rid_watch = run_id(&client.config().session_id, 1);
        let canceller = thread::spawn(move || {
            iter2_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("iter2 sent");
            let rt = RuntimeBuilder::new_current_thread()
                .enable_all()
                .build()
                .expect("poll runtime");
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut checkpointed = false;
            while Instant::now() < deadline {
                if let Ok(Some(rec)) = rt.block_on(store_watch.load(&rid_watch))
                    && rec.messages.len() >= 3
                {
                    checkpointed = true;
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            assert!(
                checkpointed,
                "iter 1 completed pair must be checkpointed before cancel"
            );
            cancel_bg.store(true, Ordering::SeqCst);
        });
        let mut vamp_ready_opt = Some(vamp_ready_tx);
        let res = client.stream_response(
            TurnId::new(1),
            &[ChatMessage {
                role: ChatRole::User,
                content: "Read note".to_owned(),
            }],
            &FlagCancel { cancelled: cancel },
            &mut |ev| {
                if matches!(&ev, ResponderEvent::TextDelta(t) if t == "VAMP_B")
                    && let Some(tx) = vamp_ready_opt.take()
                {
                    let _sent: Result<(), mpsc::SendError<()>> = tx.send(());
                }
            },
        );
        let _released: Result<(), mpsc::SendError<()>> = release_tx.send(());
        canceller.join().expect("canceller join");
        assert_eq!(res, Err(PortError::Cancelled));
        let dump = serde_json::to_string(&load_stored_record(&client).messages).expect("dump");
        assert!(!dump.contains("UNHEARD_ITER1_TEXT"));
        assert!(!dump.contains("UNHEARD_ITER2_TEXT"));
        assert!(!dump.contains("VAMP_B"));
        assert!(dump.contains("read_file"));
        assert!(dump.contains("contents"));
        local_stop.store(true, Ordering::SeqCst);
        frontier_handle.join().expect("frontier join");
        local_handle.join().expect("local join");
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "Verifies whitespace-only chunk before mid-stream disconnect falls back while substantive text vetoes fallback"
    )]
    fn whitespace_only_delta_allows_fallback_and_substantive_text_vetoes_fallback() {
        let local_calls = Arc::new(AtomicUsize::new(0));
        let local_calls_ref = Arc::clone(&local_calls);
        let (local_url, local_stop, local_handle) = spawn_dynamic_server(move |mut stream| {
            let Some((_line, _body)) = try_read_http_request(&mut stream) else {
                return;
            };
            let _prev = local_calls_ref.fetch_add(1, Ordering::SeqCst);
            write_chunked_ndjson_best_effort(
                &mut stream,
                &[
                    "{\"message\":{\"role\":\"assistant\",\"content\":\"Fallback answer.\"},\"done\":false}\n",
                    "{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true}\n",
                ],
            );
        });

        // Subcase A: whitespace-only delta followed by truncated disconnect -> falls back.
        let (ws_url, ws_handle) = spawn_loopback_server(1, move |_idx, mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            stream.write_all(headers.as_bytes()).expect("headers");
            let chunk =
                "{\"message\":{\"role\":\"assistant\",\"content\":\"\\n   \\t\"},\"done\":false}\n";
            let frame = format!("{:x}\r\n{chunk}\r\n", chunk.len());
            stream.write_all(frame.as_bytes()).expect("chunk");
            stream.flush().expect("flush");
            // Drop socket abruptly without terminating chunked stream -> Transient::Network.
        });
        let mut ws_client = TalosLlmClient::new(TalosConfig {
            base_url: local_url.clone(),
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::Ollama,
                model: "cloud-model".to_owned(),
                base_url: Some(ws_url),
                vamp: VampConfig {
                    vamp_delay: Duration::from_secs(5),
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build ws_client");
        ws_client
            .stream_response(
                TurnId::new(1),
                &[ChatMessage {
                    role: ChatRole::User,
                    content: "Whitespace drop".to_owned(),
                }],
                &FlagCancel {
                    cancelled: Arc::new(AtomicBool::new(false)),
                },
                &mut |_| {},
            )
            .expect("whitespace-only disconnect must fail open to local");
        let ws_tel = ws_client.last_escalation_telemetry().expect("ws_tel");
        assert!(ws_tel.fell_back_to_local);
        assert_eq!(ws_tel.executed_tier, Some(ExecutedTier::Local));
        assert_eq!(ws_tel.outcome, EscalationTurnOutcome::Completed);
        assert_eq!(local_calls.load(Ordering::SeqCst), 1);

        // Subcase B: substantive delta followed by truncated disconnect -> vetoes fallback.
        let (sub_url, sub_handle) = spawn_loopback_server(1, move |_idx, mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            stream.write_all(headers.as_bytes()).expect("headers");
            let chunk = "{\"message\":{\"role\":\"assistant\",\"content\":\"Substantive start.\"},\"done\":false}\n";
            let frame = format!("{:x}\r\n{chunk}\r\n", chunk.len());
            stream.write_all(frame.as_bytes()).expect("chunk");
            stream.flush().expect("flush");
        });
        let mut sub_client = TalosLlmClient::new(TalosConfig {
            base_url: local_url,
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::Ollama,
                model: "cloud-model".to_owned(),
                base_url: Some(sub_url),
                vamp: VampConfig {
                    vamp_delay: Duration::from_secs(5),
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build sub_client");
        let sub_res = sub_client.stream_response(
            TurnId::new(2),
            &[ChatMessage {
                role: ChatRole::User,
                content: "Substantive drop".to_owned(),
            }],
            &FlagCancel {
                cancelled: Arc::new(AtomicBool::new(false)),
            },
            &mut |_| {},
        );
        assert!(matches!(sub_res, Err(PortError::Unavailable(_))));
        let sub_tel = sub_client.last_escalation_telemetry().expect("sub_tel");
        assert!(!sub_tel.fell_back_to_local);
        assert_eq!(sub_tel.outcome, EscalationTurnOutcome::Failed);
        assert_eq!(
            local_calls.load(Ordering::SeqCst),
            1,
            "local Ollama must not be called after substantive frontier text"
        );

        local_stop.store(true, Ordering::SeqCst);
        ws_handle.join().expect("ws join");
        sub_handle.join().expect("sub join");
        local_handle.join().expect("local join");
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "Verifies secret redaction across successful vamp utterances, neutral opener prompt, warm_up errors, and compaction warnings including Debug output"
    )]
    fn redaction_covers_vamp_utterances_warm_up_and_compaction_warnings() {
        let secret = "fixture-deep-redaction-token";
        let (local_url, local_stop, local_handle) = spawn_dynamic_server(move |mut stream| {
            let Some((line, body)) = try_read_http_request(&mut stream) else {
                return;
            };
            if line.contains("/api/show") {
                write_json_response(&mut stream, "200 OK", &json!({}));
            } else if body.get("stream") == Some(&json!(false)) {
                write_raw_http_error(
                    &mut stream,
                    "500 Internal Server Error",
                    "application/json",
                    &json!({"error": format!("server echoed {secret}")}).to_string(),
                );
            } else {
                let chunk1 = format!(
                    "{{\"message\":{{\"role\":\"assistant\",\"content\":{}}},\"done\":false}}\n",
                    json!(format!("Echoing {secret} now."))
                );
                let chunk2 =
                    "{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true}\n";
                write_chunked_ndjson_best_effort(&mut stream, &[&chunk1, chunk2]);
            }
        });
        let (vamp_done_tx, vamp_done_rx) = mpsc::channel();
        let (frontier_url, frontier_handle) = spawn_loopback_server(1, move |_idx, mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            vamp_done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("caller must observe vamp opener and SegmentDone before frontier reply");
            write_sse_response(
                &mut stream,
                &[
                    r#"{"choices":[{"delta":{"content":"Ok."},"finish_reason":"stop"}]}"#,
                    "[DONE]",
                ],
            );
        });

        let (tel_tx, tel_rx) = mpsc::channel();
        let mut client = TalosLlmClient::new(TalosConfig {
            base_url: local_url,
            compact_threshold_pct: 1,
            compact_keep_recent_messages: 1,
            frontier: FrontierConfig {
                mode: FrontierMode::Always,
                provider: FrontierProvider::OpenRouter,
                model: "openai/gpt-5".to_owned(),
                base_url: Some(frontier_url),
                api_key: Some(secret.to_owned()),
                vamp: VampConfig {
                    vamp_delay: Duration::from_millis(10),
                    ..VampConfig::default()
                },
                ..FrontierConfig::default()
            },
            ..TalosConfig::default()
        })
        .expect("build client")
        .with_escalation_telemetry_sender(tel_tx);

        // 1. warm_up error redacts secret.
        let warm_err = client.warm_up().expect_err("warm_up 500 errors");
        assert!(!warm_err.to_string().contains(secret));

        // 2. Successful vamp echoing secret + user_utterance containing secret redacted in telemetry & Debug.
        let mut saw_vamp_text = false;
        let mut vamp_done_opt = Some(vamp_done_tx);
        client
            .stream_response(
                TurnId::new(1),
                &[ChatMessage {
                    role: ChatRole::User,
                    content: format!("Please check {secret}"),
                }],
                &FlagCancel {
                    cancelled: Arc::new(AtomicBool::new(false)),
                },
                &mut |ev| {
                    if matches!(&ev, ResponderEvent::TextDelta(t) if t.contains("Echoing")) {
                        saw_vamp_text = true;
                    }
                    if saw_vamp_text
                        && matches!(&ev, ResponderEvent::SegmentDone)
                        && let Some(tx) = vamp_done_opt.take()
                    {
                        let _sent: Result<(), mpsc::SendError<()>> = tx.send(());
                    }
                },
            )
            .expect("frontier turn succeeds");
        let pushed = tel_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("pushed tel");
        let pulled = client.last_escalation_telemetry().expect("pulled tel");
        assert_eq!(&pushed, pulled);
        assert_eq!(
            pushed.vamp_utterances.len(),
            1,
            "opener vamp utterance must be recorded"
        );
        let utt = pushed.vamp_utterances.first().expect("opener utterance");
        assert!(
            utt.text.contains("<redacted>") && !utt.text.contains(secret),
            "vamp utterance text must be redacted: {:?}",
            utt.text
        );
        assert!(
            matches!(
                &utt.kind,
                VampPromptKind::NeutralOpener { user_utterance }
                    if user_utterance.contains("<redacted>") && !user_utterance.contains(secret)
            ),
            "nested NeutralOpener::user_utterance must be redacted: {:?}",
            utt.kind
        );
        assert!(
            !serde_json::to_string(&pushed)
                .expect("json")
                .contains(secret)
        );
        assert!(!format!("{client:?}").contains(secret));

        // 3. Proactive compaction warning echoing secret redacted in compaction_warnings & Debug.
        seed_store_messages(
            &client,
            vec![
                Message::User {
                    content: vec![UserBlock::Text("old question ".repeat(150))],
                },
                Message::Assistant {
                    content: vec![ContentBlock::Text("old answer ".repeat(150))],
                },
                Message::User {
                    content: vec![UserBlock::Text("recent question".to_owned())],
                },
            ],
        );
        let _local_res = client.execute_local_turn(
            TurnId::new(2),
            "trigger compaction",
            &FlagCancel {
                cancelled: Arc::new(AtomicBool::new(false)),
            },
            &mut |_| {},
        );
        assert!(
            !client.compaction_warnings().is_empty(),
            "expected proactive compaction warning"
        );
        for warning in client.compaction_warnings() {
            assert!(!warning.contains(secret));
        }
        assert!(!format!("{client:?}").contains(secret));

        local_stop.store(true, Ordering::SeqCst);
        frontier_handle.join().expect("frontier join");
        local_handle.join().expect("local join");
    }
}
