//! Streaming responder / LLM client adapters for `voice-engine`.

pub mod ollama;

pub use ollama::{
    DEFAULT_KEEP_ALIVE, DEFAULT_OLLAMA_BASE_URL, DEFAULT_OLLAMA_MODEL, DEFAULT_SYSTEM_PROMPT,
    MAX_LLM_VOCAB_HINT_CHARS, MAX_LLM_VOCAB_TERMS, OllamaConfig, OllamaLlmClient,
};
