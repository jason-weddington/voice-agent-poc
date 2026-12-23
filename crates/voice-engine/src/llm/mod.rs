//! Streaming responder / LLM client adapters for `voice-engine`.

pub mod ollama;
mod production;
mod reply_language;
pub mod router;
pub mod script_tool;
pub(crate) mod search_files;
pub mod talos;
mod translation;
pub mod vamp;

pub use ollama::{
    DEFAULT_KEEP_ALIVE, DEFAULT_OLLAMA_BASE_URL, DEFAULT_OLLAMA_MODEL, DEFAULT_SYSTEM_PROMPT,
    MAX_LLM_VOCAB_HINT_CHARS, MAX_LLM_VOCAB_TERMS, OLLAMA_CLOUD_MODELS, OllamaConfig,
    OllamaLlmClient, list_chat_models,
};
pub(crate) use production::write_llm_startup_diagnostics;
pub use production::{LlmBackend, ProductionLlmClient, ProductionLlmConfig};
pub use router::{
    BinaryClassifier, ClassifierPrediction, ConfidenceGatedRouter,
    DEFAULT_LOCAL_CONFIDENCE_THRESHOLD, DEFAULT_MAX_RECENT_TURNS, DEFAULT_ROUTER_CONNECT_TIMEOUT,
    DEFAULT_ROUTER_OLLAMA_MODEL, DEFAULT_ROUTER_READ_TIMEOUT, DEFAULT_ROUTER_TIMEOUT,
    EscalationRouter, MAX_ROUTER_TIMEOUT, OllamaBinaryClassifier, OllamaRouterConfig,
    RouteDecision, RouteSource, RouterConfig, RouterEvalReport, RouterEvalTurn, RoutingInput,
    RoutingOutcome, classify_fast_path, evaluate_session_jsonl,
};
pub use script_tool::{
    DEFAULT_MAX_SCRIPT_OUTPUT_BYTES, DEFAULT_PYTHON_BIN, DEFAULT_SCRIPT_TIMEOUT,
    MAX_SCRIPT_TIMEOUT, RUN_SCRIPT_TOOL_NAME, RunScriptConfig, RunScriptTool,
};
pub use talos::{
    AnthropicProviderConfig, DEFAULT_TALOS_COMPACT_KEEP_RECENT_MESSAGES,
    DEFAULT_TALOS_COMPACT_THRESHOLD_PCT, DEFAULT_TALOS_MAX_ITERATIONS,
    DEFAULT_TALOS_MCP_CONNECT_TIMEOUT, DEFAULT_TALOS_NUM_CTX, DEFAULT_TALOS_SESSION_ID, Effort,
    EscalationTurnOutcome, EscalationTurnTelemetry, ExecutedTier, FRONTIER_FALLBACK_NOTE,
    FrontierConfig, FrontierMode, FrontierProvider, McpConnectReport, McpServerConfig, TalosConfig,
    TalosLlmClient, TalosProvider, ThinkLevel,
};
pub(crate) use translation::require_translation_pair;
pub use translation::{TranslationConfig, TranslationLlmClient};
pub use vamp::{
    DEFAULT_MAX_VAMP_TOKENS, DEFAULT_VAMP_DELAY, DEFAULT_VAMP_TIMEOUT,
    FRONTIER_AFTER_VAMP_INSTRUCTION, FrontierEvent, OllamaVampConfig, OllamaVampGenerator,
    OrderedDeltaBuffer, VampConfig, VampCoordinator, VampGenerator, VampPrompt, VampPromptKind,
    VampSegmentKind, VampTriggerMode, VampTurnOutcome, VampUtterance, build_neutral_opener_prompt,
    build_tool_status_beat_prompt, build_vamp_prompt,
};
