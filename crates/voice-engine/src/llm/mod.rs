//! Streaming responder / LLM client adapters for `voice-engine`.

pub mod ollama;
pub mod router;
pub mod script_tool;
pub(crate) mod search_files;
pub mod talos;
pub mod vamp;

pub use ollama::{
    DEFAULT_KEEP_ALIVE, DEFAULT_OLLAMA_BASE_URL, DEFAULT_OLLAMA_MODEL, DEFAULT_SYSTEM_PROMPT,
    MAX_LLM_VOCAB_HINT_CHARS, MAX_LLM_VOCAB_TERMS, OllamaConfig, OllamaLlmClient,
};
pub use script_tool::{
    DEFAULT_MAX_SCRIPT_OUTPUT_BYTES, DEFAULT_PYTHON_BIN, DEFAULT_SCRIPT_TIMEOUT,
    MAX_SCRIPT_TIMEOUT, RUN_SCRIPT_TOOL_NAME, RunScriptConfig, RunScriptTool,
};
pub use talos::{
    DEFAULT_TALOS_COMPACT_KEEP_RECENT_MESSAGES, DEFAULT_TALOS_COMPACT_THRESHOLD_PCT,
    DEFAULT_TALOS_MAX_ITERATIONS, DEFAULT_TALOS_MCP_CONNECT_TIMEOUT, DEFAULT_TALOS_NUM_CTX,
    DEFAULT_TALOS_SESSION_ID, McpConnectReport, McpServerConfig, TalosConfig, TalosLlmClient,
    ThinkLevel,
};
