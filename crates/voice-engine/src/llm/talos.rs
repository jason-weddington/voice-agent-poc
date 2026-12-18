//! Embedded Talos harness [`LlmClient`] adapter backed by upstream
//! `harness::ollama::OllamaBackend` native streaming, Streamable HTTP MCP tool
//! support, optional allowlisted Python script execution (`run_script`),
//! barge-in reconciliation, and Tier-3 prose compaction.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use harness::engine::{
    EngineEvent, EngineEventSink, LoopOutcome, Persistence, RunConfig, RunResult, StopPolicy,
    run_id, run_turn, should_compact,
};
use harness::exec::{ChangeObserver, TreeObservation};
use harness::mcp::connect_and_register;
pub use harness::mcp::{McpConnectReport, McpServerConfig};
use harness::model::{
    BackendError, CancelSignal, ContentBlock, Message, TerminalKind, TransientKind, UserBlock,
};
pub use harness::ollama::ThinkLevel;
use harness::ollama::{KeepAlive, OllamaBackend, resolve_context_length};
use harness::run_record::{
    BudgetConsumed, BudgetLimits, Budgets, Disposition, DurableFacts, FailureMode, Phase,
    ProjectConfig, RunRecord, SCHEMA_VERSION, Task,
};
use harness::store::{RunStore, SqliteRunStore};
use harness::time::format_rfc3339;
use harness::tool::{StubOffloadSink, Tool, ToolCtx, ToolRegistry, ToolResult};
use harness::tools::list_files::ListFilesTool;
use harness::tools::read_file::{NumberedReadFileTool, READ_FILE_TOOL_NAME};
use harness::workspace::Workspace;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};
use tokio::sync::watch;
use voice_core::ports::{CancelCheck, LlmClient, PortError};
use voice_core::{ChatMessage, ChatRole, ResponderEvent, TurnId};

use super::ollama::{
    DEFAULT_KEEP_ALIVE, DEFAULT_OLLAMA_BASE_URL, DEFAULT_OLLAMA_MODEL, DEFAULT_SYSTEM_PROMPT,
    format_effective_system_prompt,
};
use super::script_tool::{RUN_SCRIPT_TOOL_NAME, RunScriptConfig, RunScriptTool};
use super::search_files::{SEARCH_FILES_TOOL_NAME, SearchFilesTool};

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

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(30);
const CANCEL_POLL_SLICE: Duration = Duration::from_millis(10);
const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;
const MAX_RESPONSE_BODY_BYTES: usize = 1024 * 1024;
const CANCELLED_BACKEND_MSG: &str = "turn cancelled by barge-in";
const SUMMARY_USER_PREFIX: &str = "[Conversation summary of earlier turns]\n";
const SUMMARY_ASSISTANT_ACK: &str =
    "Understood. I have the context from our earlier conversation and will continue naturally.";
const COMPACT_SYSTEM_PROMPT: &str = "Summarize the earlier conversation turns into concise, factual prose preserving key user preferences, decisions, facts, and tool outcomes. Reply with the summary only.";

/// Configuration for [`TalosLlmClient`].
#[derive(Debug, Clone)]
pub struct TalosConfig {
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
    /// Upstream `harness` `0.19.0` streaming turns use `harness::model::CHAT_READ_TIMEOUT`.
    /// Must be non-zero.
    pub connect_timeout: Duration,
    /// Per-read HTTP inactivity timeout for `warm_up` and Tier-3 summarization (and local vamp
    /// setup). Upstream `harness` `0.19.0` streaming turns use `harness::model::CHAT_READ_TIMEOUT`.
    /// Must be non-zero.
    pub read_timeout: Duration,
}

impl Default for TalosConfig {
    fn default() -> Self {
        Self {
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
        }
    }
}

impl TalosConfig {
    /// Validates endpoint URL, model metadata, session parameters, and timeouts.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if `base_url` is not a plain `http://` URL with a
    /// non-empty host without whitespace, if `model`, `keep_alive`, or `session_id` is empty,
    /// if `keep_alive` fails to parse as a [`KeepAlive`], if `workspace_root` is `Some` with
    /// an empty path, if `allow_script_dir` fails [`RunScriptConfig::validate`], if `num_ctx`
    /// is `Some(0)`, if `max_iterations` or `compact_keep_recent_messages` is `0`, or if any
    /// timeout is zero.
    pub fn validate(&self) -> Result<(), PortError> {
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
        if self.num_ctx == Some(0) {
            return Err(PortError::Failed(
                "TalosConfig num_ctx must be non-zero when specified".to_owned(),
            ));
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

/// Embedded Talos harness [`LlmClient`] backed by upstream
/// `harness::ollama::OllamaBackend` native `turn_stream`, persistent `SqliteRunStore`
/// state, fail-open Streamable HTTP MCP tools, optional allowlisted Python `run_script`
/// execution, barge-in reconciliation, and Tier-3 prose compaction.
pub struct TalosLlmClient {
    config: TalosConfig,
    base_url: String,
    keep_alive: KeepAlive,
    effective_system_prompt: String,
    effective_num_ctx: u32,
    ollama_backend: OllamaBackend,
    runtime: Runtime,
    http_client: Client,
    store: Arc<SqliteRunStore>,
    tools: ToolRegistry,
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
            .field("script_dir", &self.script_dir)
            .field("mcp_reports", &self.mcp_reports)
            .field("last_raw_prompt_tokens", &self.last_raw_prompt_tokens)
            .field("compaction_warnings", &self.compaction_warnings)
            .finish_non_exhaustive()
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
    /// opens `SqliteRunStore`, registers local workspace / `run_script` tools, and
    /// connects configured MCP servers fail-open.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if [`TalosConfig::validate`] fails, if the `tokio`
    /// runtime or HTTP client cannot be built, or if `SqliteRunStore`, `RunScriptTool`,
    /// or `ToolCtx` fails to initialize.
    pub fn new(config: TalosConfig) -> Result<Self, PortError> {
        config.validate()?;
        let base_url = config.base_url.trim().trim_end_matches('/').to_owned();
        let keep_alive = KeepAlive::from_str(&config.keep_alive).map_err(|err| {
            PortError::Failed(format!("TalosConfig keep_alive is invalid: {err}"))
        })?;
        let effective_system_prompt = config.effective_system_prompt();
        let effective_num_ctx = config.num_ctx.unwrap_or(DEFAULT_TALOS_NUM_CTX);
        let ollama_backend = build_ollama_backend(
            &config.model,
            &base_url,
            effective_num_ctx,
            config.think,
            keep_alive.clone(),
        );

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

        let tool_ctx = build_tool_ctx(config.workspace_root.as_deref())?;
        let (cancel_tx, _) = watch::channel(false);
        let (tools, script_dir, mcp_reports) =
            assemble_tool_registry(&runtime, &config, &cancel_tx)?;

        Ok(Self {
            config,
            base_url,
            keep_alive,
            effective_system_prompt,
            effective_num_ctx,
            ollama_backend,
            runtime,
            http_client,
            store: Arc::new(store),
            tools,
            tool_ctx,
            script_dir,
            mcp_reports,
            cancel_tx,
            last_raw_prompt_tokens: None,
            compaction_warnings: Vec::new(),
        })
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
    /// [`OllamaBackend`] if `effective_num_ctx` changed, and sends a non-streaming
    /// `POST /api/chat` warm-up request.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Unavailable`] on transport/timeout failure or [`PortError::Failed`]
    /// if Ollama returns a non-success HTTP status, malformed JSON, or an error payload.
    pub fn warm_up(&mut self) -> Result<(), PortError> {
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
            self.ollama_backend = build_ollama_backend(
                &self.config.model,
                &self.base_url,
                self.effective_num_ctx,
                self.config.think,
                self.keep_alive.clone(),
            );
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

        self.runtime.block_on(async move {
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
        if cancel.is_cancelled(turn_id) {
            return Err(PortError::Cancelled);
        }

        let user_prompt = latest_user_prompt(messages)?;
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
            self.build_turn_run_config(user_prompt.clone(), sink, cancel_signal.clone());
        let persistence = self.build_turn_persistence();
        let compactor_ctx = self.build_compaction_context(&chat_url, &last_raw_prompt);

        let initial_raw_prompt_tokens = self.last_raw_prompt_tokens;
        let runtime = &self.runtime;
        let backend = &self.ollama_backend;
        let tools = &self.tools;
        let tool_ctx = &self.tool_ctx;
        let cancel_tx = &self.cancel_tx;
        let delivered_ref = &delivered;
        let snapshot_ref = &pre_turn_snapshot;
        let user_prompt_ref = user_prompt.as_str();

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
                    user_prompt_ref,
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

        self.compaction_warnings
            .extend(worker_outcome.warnings().iter().cloned());

        let is_cancelled_outcome = is_cancelled_worker_outcome(&worker_outcome);
        if poll_summary.cancelled || cancel.is_cancelled(turn_id) || is_cancelled_outcome {
            self.reconcile_after_cancel(
                &user_prompt,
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

        finish_worker_outcome(worker_outcome, poll_summary.delivered_any_text, on_event)
    }
}

fn finish_worker_outcome(
    worker_outcome: WorkerOutcome,
    delivered_any_text: bool,
    on_event: &mut dyn FnMut(ResponderEvent),
) -> Result<(), PortError> {
    match worker_outcome {
        WorkerOutcome::Completed { result, .. } => {
            map_loop_outcome("Ollama", result.outcome, delivered_any_text, on_event)
        }
        WorkerOutcome::Failed { error, .. } => Err(error),
        WorkerOutcome::WorkerPanicked => Err(PortError::Failed(
            "Talos worker thread panicked while executing turn".to_owned(),
        )),
    }
}

fn assemble_tool_registry(
    runtime: &Runtime,
    config: &TalosConfig,
    cancel_tx: &watch::Sender<bool>,
) -> Result<(ToolRegistry, Option<PathBuf>, Vec<McpConnectReport>), PortError> {
    let mut raw_registry = ToolRegistry::new();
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
    Ok((tools, script_dir, mcp_reports))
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
            http_client: &self.http_client,
            chat_url,
            model: &self.config.model,
            keep_alive: &self.keep_alive,
            effective_num_ctx: self.effective_num_ctx,
            system_prompt: &self.effective_system_prompt,
            tool_schemas: self.tools.list(),
            session_id: &self.config.session_id,
            compact_threshold_pct: self.config.compact_threshold_pct,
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
            model_label: format!("ollama:{}", self.config.model),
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
            self.compaction_warnings.push(warning);
        }
    }

    fn build_turn_run_config(
        &self,
        user_prompt: String,
        sink: Arc<VoiceEventSink>,
        cancel_signal: CancelSignal,
    ) -> RunConfig {
        // Leave RunConfig::effort explicitly None so OllamaBackend::with_think governs.
        RunConfig::new(user_prompt, self.config.max_iterations)
            .with_system_prompt(self.effective_system_prompt.clone())
            .with_stop_policy(StopPolicy::EndTurn)
            .with_change_observer(Arc::new(NoopChangeObserver))
            .with_event_sink(sink)
            .with_cancel(cancel_signal)
            .with_compact_threshold_pct(self.config.compact_threshold_pct)
            .with_mcp_reports(self.mcp_reports.clone())
            .with_max_retries(0)
            .with_retry_backoff_base(Duration::ZERO)
    }
}

struct PollSummary {
    delivered_any_text: bool,
    cancelled: bool,
}

fn trigger_cancel(cancel_signal: &CancelSignal, cancel_tx: &watch::Sender<bool>) {
    cancel_signal.cancel();
    let _: bool = cancel_tx.send_replace(true);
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
    let mut cancelled = false;

    loop {
        if cancel.is_cancelled(turn_id) {
            cancelled = true;
            trigger_cancel(cancel_signal, cancel_tx);
            break;
        }

        match bridge_rx.recv_timeout(CANCEL_POLL_SLICE) {
            Ok(BridgeItem::TextDelta {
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
            Ok(BridgeItem::SegmentDone) => {
                if cancel.is_cancelled(turn_id) {
                    cancelled = true;
                    trigger_cancel(cancel_signal, cancel_tx);
                    break;
                }
                on_event(ResponderEvent::SegmentDone);
                if cancel.is_cancelled(turn_id) {
                    cancelled = true;
                    trigger_cancel(cancel_signal, cancel_tx);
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

fn latest_user_prompt(messages: &[ChatMessage]) -> Result<String, PortError> {
    messages
        .iter()
        .rev()
        .find(|msg| msg.role == ChatRole::User)
        .map(|msg| msg.content.clone())
        .ok_or_else(|| {
            PortError::Failed(
                "TalosLlmClient::stream_response requires at least one user message".to_owned(),
            )
        })
}

fn map_loop_outcome(
    provider_label: &str,
    outcome: LoopOutcome,
    delivered_any_text: bool,
    on_event: &mut dyn FnMut(ResponderEvent),
) -> Result<(), PortError> {
    match outcome {
        LoopOutcome::Cancelled { .. } => Err(PortError::Cancelled),
        LoopOutcome::StoppedWithoutFinish => {
            on_event(ResponderEvent::TurnComplete);
            Ok(())
        }
        LoopOutcome::Finished(disposition) => match disposition {
            Disposition::Done { .. }
            | Disposition::AlreadySatisfied { .. }
            | Disposition::Answer { .. } => {
                on_event(ResponderEvent::TurnComplete);
                Ok(())
            }
            Disposition::Blocked { decision_needed } => Err(PortError::Failed(format!(
                "Talos turn blocked: {decision_needed}"
            ))),
            Disposition::Failed {
                mode: FailureMode::Truncated,
                summary,
            } => {
                if delivered_any_text {
                    on_event(ResponderEvent::TurnComplete);
                    Ok(())
                } else {
                    Err(PortError::Failed(summary))
                }
            }
            Disposition::Failed {
                mode: FailureMode::TransientInfra,
                summary,
            } => Err(PortError::Unavailable(summary)),
            Disposition::Failed {
                mode:
                    mode @ (FailureMode::Loop
                    | FailureMode::BudgetExhausted
                    | FailureMode::PersistentToolError
                    | FailureMode::StoppedWithoutFinish
                    | FailureMode::FinishDiscipline
                    | FailureMode::AnswerSchemaExhausted),
                summary,
            } => Err(PortError::Failed(format!(
                "Talos turn failed ({mode:?}): {summary}"
            ))),
        },
        LoopOutcome::MaxIterations => Err(PortError::Failed(
            "Talos turn exceeded max_iterations without completing".to_owned(),
        )),
        LoopOutcome::BudgetExhausted { summary } => Err(PortError::Failed(format!(
            "Talos turn exhausted budget: {summary}"
        ))),
        LoopOutcome::BackendError(err) => match err {
            BackendError::Cancelled { .. } => Err(PortError::Cancelled),
            BackendError::Transient {
                kind: kind @ (TransientKind::Network | TransientKind::Timeout),
                ..
            } => Err(PortError::Unavailable(format!(
                "{provider_label} transient backend failure ({kind:?})"
            ))),
            BackendError::Transient {
                kind:
                    kind @ (TransientKind::RateLimit
                    | TransientKind::Overloaded
                    | TransientKind::ServerError),
                retry_after,
            } => Err(PortError::Failed(format!(
                "{provider_label} backend failure ({kind:?}, retry_after={retry_after:?})"
            ))),
            BackendError::ContextLengthExceeded => Err(PortError::Failed(format!(
                "{provider_label} request exceeded context length"
            ))),
            BackendError::Terminal {
                kind:
                    kind @ (TerminalKind::UsageLimit
                    | TerminalKind::Auth
                    | TerminalKind::BadRequest
                    | TerminalKind::UnknownModel
                    | TerminalKind::SchemaRejected
                    | TerminalKind::Other),
                message,
            } => Err(PortError::Failed(format!(
                "{provider_label} terminal error ({kind:?}): {message}"
            ))),
            BackendError::Protocol { message, .. } => Err(PortError::Failed(format!(
                "{provider_label} protocol error: {message}"
            ))),
        },
    }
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
            let turn_user_boundary = if matches!(rec.messages.last(), Some(Message::User { .. })) {
                pre_turn_msg_len
            } else {
                pre_turn_msg_len.saturating_add(1)
            };
            PreTurnSnapshotState::Loaded(PreTurnSnapshot {
                pre_turn_msg_len,
                turn_user_boundary,
            })
        }
        Ok(None) => PreTurnSnapshotState::Empty,
        Err(err) => {
            PreTurnSnapshotState::Failed(format!("pre-turn SqliteRunStore snapshot failed: {err}"))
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
    while let (Some(Message::Assistant { .. }), Some(Message::User { .. })) = (
        record.messages.get(completed_boundary),
        record.messages.get(completed_boundary.saturating_add(1)),
    ) {
        completed_boundary = completed_boundary.saturating_add(2);
        completed_iters = completed_iters.saturating_add(1);
    }
    let active_iter = completed_iters.saturating_add(1);

    if tool_phase_iter >= active_iter {
        if record.messages.len() > completed_boundary
            && let Some(Message::Assistant { content }) = record.messages.last()
        {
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
    backend: &OllamaBackend,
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

    if compactor.compact_threshold_pct > 0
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

    let first_run = run_turn(backend, tools, tool_ctx, run_config, persistence).await;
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

    match run_turn(backend, tools, tool_ctx, run_config, persistence).await {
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

async fn summarize_older_messages(
    compactor: &CompactionContext<'_>,
    older: &[Message],
) -> Result<String, String> {
    let transcript = render_transcript_for_summary(older, compactor.effective_num_ctx);
    let user_msg = format!(
        "Summarize the following earlier conversation turns concisely for continuity:\n\n{transcript}"
    );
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
    TextDelta {
        iteration: u32,
        text: String,
        ack: mpsc::Sender<()>,
    },
    SegmentDone,
}

#[derive(Default)]
struct DeliveredTracker {
    iteration: u32,
    text: String,
    delivered_any: bool,
}

fn record_delivered_text(tracker: &Arc<Mutex<DeliveredTracker>>, iteration: u32, delta: &str) {
    if let Ok(mut guard) = tracker.lock() {
        if guard.iteration != iteration {
            guard.iteration = iteration;
            guard.text.clear();
        }
        if !delta.is_empty() {
            guard.delivered_any = true;
            guard.text.push_str(delta);
        }
    }
}

fn read_delivered_for_iteration(tracker: &Arc<Mutex<DeliveredTracker>>, iteration: u32) -> String {
    match tracker.lock() {
        Ok(guard) if guard.iteration == iteration => guard.text.clone(),
        Ok(_) | Err(_) => String::new(),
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
                    .send(BridgeItem::TextDelta {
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
            LoopOutcome::Cancelled { partial: None },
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
            LoopOutcome::BackendError(BackendError::Cancelled {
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
            LoopOutcome::BackendError(BackendError::Terminal {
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
}
