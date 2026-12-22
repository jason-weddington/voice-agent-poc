//! Backend selection for production sessions: the Talos or Ollama [`LlmClient`] and its startup
//! diagnostics.

use std::fmt;
use std::io::Write;

use voice_core::ports::{CancelCheck, LlmClient, PortError};
use voice_core::{ChatMessage, ResponderEvent, TurnId};

use super::{
    McpConnectReport, McpServerConfig, OllamaConfig, OllamaLlmClient, TalosConfig, TalosLlmClient,
};

/// Selectable LLM backend implementation for `voice-cli`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum LlmBackend {
    /// Embedded Talos harness client (`TalosLlmClient`) with session DB, thinking, and MCP support.
    #[default]
    Talos,
    /// Direct streaming Ollama client fallback (`OllamaLlmClient`).
    Ollama,
}

impl LlmBackend {
    /// Returns the CLI string spelling of this backend (`"talos"` or `"ollama"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Talos => "talos",
            Self::Ollama => "ollama",
        }
    }
}

impl fmt::Display for LlmBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The language model a live session talks to, with that backend's resolved settings.
#[derive(Debug, Clone)]
pub enum ProductionLlmConfig {
    /// Embedded Talos harness client, with session database, thinking, tools and MCP support.
    Talos(Box<TalosConfig>),
    /// Direct streaming Ollama client.
    Ollama(OllamaConfig),
}

impl ProductionLlmConfig {
    /// Returns the model tag of the selected backend.
    #[must_use]
    pub(crate) fn model(&self) -> &str {
        match self {
            Self::Talos(config) => &config.model,
            Self::Ollama(config) => &config.model,
        }
    }

    /// Validates the selected backend's settings.
    ///
    /// # Errors
    ///
    /// Returns the backend config's own `validate()` error.
    pub(crate) fn validate(&self) -> Result<(), PortError> {
        match self {
            Self::Talos(config) => config.validate(),
            Self::Ollama(config) => config.validate(),
        }
    }
}

/// Runtime [`LlmClient`] wrapper unifying [`TalosLlmClient`] and [`OllamaLlmClient`].
#[derive(Debug)]
pub enum ProductionLlmClient {
    /// Embedded Talos harness client (`--llm-backend talos`, default).
    Talos(Box<TalosLlmClient>),
    /// Direct streaming Ollama client fallback (`--llm-backend ollama`).
    Ollama(OllamaLlmClient),
}

impl ProductionLlmClient {
    /// Constructs a [`ProductionLlmClient::Talos`] from a validated [`TalosConfig`].
    ///
    /// # Errors
    ///
    /// Propagates any initialization error from [`TalosLlmClient::new`].
    pub fn from_talos(config: TalosConfig) -> Result<Self, PortError> {
        TalosLlmClient::new(config).map(|client| Self::Talos(Box::new(client)))
    }

    /// Constructs a [`ProductionLlmClient::Ollama`] from a validated [`OllamaConfig`].
    ///
    /// # Errors
    ///
    /// Propagates any initialization error from [`OllamaLlmClient::new`].
    pub fn from_ollama(config: OllamaConfig) -> Result<Self, PortError> {
        OllamaLlmClient::new(config).map(Self::Ollama)
    }

    /// Returns the active [`LlmBackend`] variant.
    #[must_use]
    pub const fn backend(&self) -> LlmBackend {
        match self {
            Self::Talos(_) => LlmBackend::Talos,
            Self::Ollama(_) => LlmBackend::Ollama,
        }
    }

    /// Warms up the active LLM backend (`TalosLlmClient::warm_up` or `OllamaLlmClient::warm_up`).
    ///
    /// # Errors
    ///
    /// Propagates transport, status, or protocol errors from the underlying backend warm-up.
    pub fn warm_up(&mut self) -> Result<(), PortError> {
        match self {
            Self::Talos(client) => client.warm_up(),
            Self::Ollama(client) => client.warm_up(),
        }
    }
}

impl LlmClient for ProductionLlmClient {
    fn stream_response(
        &mut self,
        turn_id: TurnId,
        messages: &[ChatMessage],
        cancel: &dyn CancelCheck,
        on_event: &mut dyn FnMut(ResponderEvent),
    ) -> Result<(), PortError> {
        match self {
            Self::Talos(client) => client.stream_response(turn_id, messages, cancel, on_event),
            Self::Ollama(client) => client.stream_response(turn_id, messages, cancel, on_event),
        }
    }
}

fn redact_secrets_in_text(text: &str, mcp_servers: &[McpServerConfig]) -> String {
    let mut out = text.replace(['\r', '\n'], " ");
    for server in mcp_servers {
        if let Some(token) = &server.bearer_token
            && !token.is_empty()
        {
            out = out.replace(token, "<redacted>");
        }
        for (_, val) in &server.headers {
            if !val.is_empty() {
                out = out.replace(val, "<redacted>");
            }
        }
    }
    out
}

fn format_llm_startup_diagnostics(llm: &ProductionLlmClient) -> Vec<String> {
    match llm {
        ProductionLlmClient::Talos(client) => {
            let cfg = client.config();
            let store_desc = cfg
                .store_path
                .as_ref()
                .map_or_else(|| "in-memory".to_owned(), |path| path.display().to_string());
            let mut lines = vec![format!(
                "llm_backend=talos think={} num_ctx={} session_id={} session_db={}",
                cfg.think.as_str(),
                client.effective_num_ctx(),
                cfg.session_id,
                store_desc,
            )];
            for report in client.mcp_reports() {
                match report {
                    McpConnectReport::Connected {
                        name, tools, auth, ..
                    } => {
                        lines.push(format!(
                            "mcp_server={name} status=connected tools={} auth={auth}",
                            tools.len()
                        ));
                    }
                    McpConnectReport::Failed {
                        name,
                        error,
                        error_kind,
                        auth,
                        ..
                    } => {
                        let safe_reason = redact_secrets_in_text(error, &cfg.mcp_servers);
                        lines.push(format!(
                            "mcp_server={name} status=failed kind={error_kind} auth={auth} reason={safe_reason:?}"
                        ));
                    }
                }
            }
            lines
        }
        ProductionLlmClient::Ollama(_) => {
            vec!["llm_backend=ollama think=off num_ctx=default session_db=none".to_owned()]
        }
    }
}

pub(crate) fn write_llm_startup_diagnostics(
    stderr: &mut dyn Write,
    llm: &ProductionLlmClient,
) -> Result<(), PortError> {
    for line in format_llm_startup_diagnostics(llm) {
        writeln!(stderr, "{line}").map_err(|err| {
            PortError::Failed(format!("failed to write LLM diagnostics to stderr: {err}"))
        })?;
    }
    stderr.flush().map_err(|err| {
        PortError::Failed(format!("failed to flush LLM diagnostics to stderr: {err}"))
    })
}
