//! Backend selection for production sessions: the Talos or Ollama [`LlmClient`] and its startup
//! diagnostics.

use std::fmt;
use std::io::Write;

use voice_core::ports::{CancelCheck, LlmClient, PortError};
use voice_core::{ChatMessage, Language, ResponderEvent, TurnId};

use super::{
    McpConnectReport, McpServerConfig, OllamaConfig, OllamaLlmClient, TalosConfig, TalosLlmClient,
    TalosProvider, TranslationConfig, TranslationLlmClient,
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
    /// Speech translation into the session's output language through Ollama: each utterance is
    /// translated instead of answered, with no tools, context or earlier turns.
    Translation(TranslationConfig),
}

impl ProductionLlmConfig {
    /// Returns the model tag of the selected backend.
    #[must_use]
    pub(crate) fn model(&self) -> &str {
        match self {
            Self::Talos(config) => config.active_model(),
            Self::Ollama(config) => &config.model,
            Self::Translation(config) => &config.model,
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
            Self::Translation(config) => config.validate(),
        }
    }
}

/// Runtime [`LlmClient`] wrapper unifying [`TalosLlmClient`],
/// [`OllamaLlmClient`] and [`TranslationLlmClient`].
#[derive(Debug)]
pub enum ProductionLlmClient {
    /// Embedded Talos harness client (`--llm-backend talos`, default).
    Talos(Box<TalosLlmClient>),
    /// Direct streaming Ollama client fallback (`--llm-backend ollama`).
    Ollama(OllamaLlmClient),
    /// Speech translation client.
    Translation(TranslationLlmClient),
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

    /// Constructs the client `config` selects, for speech in `input_language` and, if there is
    /// one, `second_input_language`, replying or translating in `output_language`. The reply
    /// language is enforced when requested and the session is not English-only. Translation takes `input_language` alone.
    pub(crate) fn from_config(
        config: ProductionLlmConfig,
        input_language: Language,
        second_input_language: Option<Language>,
        output_language: Language,
        enforce_reply_language: bool,
    ) -> Result<Self, PortError> {
        let reply_language = (enforce_reply_language
            && (input_language != Language::English
                || second_input_language.is_some()
                || output_language != Language::English))
            .then_some(output_language);
        match config {
            ProductionLlmConfig::Talos(config) => TalosLlmClient::new(*config)?
                .with_output_language(reply_language)
                .map(|client| Self::Talos(Box::new(client))),
            ProductionLlmConfig::Ollama(config) => Ok(Self::Ollama(
                OllamaLlmClient::new(config)?.with_output_language(reply_language),
            )),
            ProductionLlmConfig::Translation(config) => {
                TranslationLlmClient::new(&config, input_language, output_language)
                    .map(Self::Translation)
            }
        }
    }

    /// Returns the active [`LlmBackend`] variant. This names the transport, so translation
    /// reports [`LlmBackend::Ollama`].
    #[must_use]
    pub const fn backend(&self) -> LlmBackend {
        match self {
            Self::Talos(_) => LlmBackend::Talos,
            Self::Ollama(_) | Self::Translation(_) => LlmBackend::Ollama,
        }
    }

    /// Returns startup connection outcomes for configured MCP servers.
    #[must_use]
    pub fn mcp_reports(&self) -> &[McpConnectReport] {
        match self {
            Self::Talos(client) => client.mcp_reports(),
            Self::Ollama(_) | Self::Translation(_) => &[],
        }
    }

    /// Warms up the active LLM backend with its own `warm_up`.
    ///
    /// # Errors
    ///
    /// Propagates transport, status, or protocol errors from the underlying backend warm-up.
    pub fn warm_up(&mut self) -> Result<(), PortError> {
        match self {
            Self::Talos(client) => client.warm_up(),
            Self::Ollama(client) => client.warm_up(),
            Self::Translation(client) => client.warm_up(),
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
            Self::Translation(client) => {
                client.stream_response(turn_id, messages, cancel, on_event)
            }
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
            let mut lines = vec![match &cfg.provider {
                TalosProvider::Ollama => format!(
                    "llm_backend=talos think={} num_ctx={} session_id={} session_db={}",
                    cfg.think.as_str(),
                    client.effective_num_ctx(),
                    cfg.session_id,
                    store_desc,
                ),
                TalosProvider::Anthropic(provider) => format!(
                    "llm_backend=talos provider=anthropic model={} effort={} session_id={} session_db={}",
                    provider.model,
                    provider.effort.as_str(),
                    cfg.session_id,
                    store_desc,
                ),
            }];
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
            if let TalosProvider::Anthropic(provider) = &cfg.provider {
                for line in &mut lines {
                    *line = line.replace(&provider.api_key, "<redacted>");
                }
            }
            lines
        }
        ProductionLlmClient::Ollama(_) => {
            vec!["llm_backend=ollama think=off num_ctx=default session_db=none".to_owned()]
        }
        ProductionLlmClient::Translation(client) => {
            vec![format!(
                "llm_backend=translation target_language={} think=off num_ctx=default session_db=none",
                client.target_language()
            )]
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

#[cfg(test)]
mod tests {
    #[test]
    fn anthropic_primary_reports_its_model_and_redacted_diagnostics() {
        let key = "fixture-diagnostic-key";
        let config = TalosConfig {
            session_id: key.to_owned(),
            provider: TalosProvider::Anthropic(crate::llm::AnthropicProviderConfig {
                model: "claude-configured".to_owned(),
                api_key: key.to_owned(),
                ..crate::llm::AnthropicProviderConfig::default()
            }),
            ..TalosConfig::default()
        };
        assert_eq!(
            ProductionLlmConfig::Talos(Box::new(config.clone())).model(),
            "claude-configured"
        );
        let client = ProductionLlmClient::from_talos(config).expect("build Anthropic client");
        let diagnostics = format_llm_startup_diagnostics(&client);
        assert_eq!(
            diagnostics,
            [
                "llm_backend=talos provider=anthropic model=claude-configured effort=low session_id=<redacted> session_db=in-memory"
            ]
        );
    }

    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    use serde_json::{Value, json};
    use voice_core::ChatRole;

    use super::*;
    use crate::ActiveTurnCancel;

    #[test]
    fn reports_are_available_only_for_talos() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let address = listener.local_addr().expect("loopback address");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("connect MCP");
            let mut request = [0; 4096];
            assert!(stream.read(&mut request).expect("read request") > 0);
            stream.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .expect("write failure");
        });
        let talos = ProductionLlmClient::from_talos(TalosConfig {
            mcp_servers: vec![McpServerConfig {
                name: "tutor".to_owned(),
                url: format!("http://{address}/mcp"),
                bearer_token: None,
                headers: vec![],
            }],
            ..TalosConfig::default()
        })
        .expect("Talos starts despite MCP failure");
        server.join().expect("mock server exits");
        assert!(matches!(talos.mcp_reports(), [
            McpConnectReport::Failed { name, .. }
        ] if name == "tutor"));
        let ollama = ProductionLlmClient::from_ollama(OllamaConfig::default()).expect("Ollama");
        assert_eq!(ollama.mcp_reports(), []);
        let translation = ProductionLlmClient::from_config(
            ProductionLlmConfig::Translation(TranslationConfig::default()),
            Language::English,
            None,
            Language::Japanese,
            true,
        )
        .expect("translation");
        assert_eq!(translation.mcp_reports(), []);
    }

    /// Records requests carrying messages and returns a minimal provider response.
    fn spawn_prompt_server(anthropic: bool) -> (String, mpsc::Receiver<Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let url = format!("http://{}", listener.local_addr().expect("local addr"));
        let (tx, rx) = mpsc::channel();
        let _handle = thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("accept");
                let mut raw = Vec::new();
                let mut buf = [0_u8; 4096];
                let body = loop {
                    let n = stream.read(&mut buf).expect("read request");
                    assert!(n > 0, "client closed before sending the body");
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(end) = raw.windows(4).position(|window| window == b"\r\n\r\n")
                        && let Ok(body) =
                            serde_json::from_slice::<Value>(&raw[end.saturating_add(4)..])
                    {
                        break body;
                    }
                };
                if anthropic {
                    assert!(raw.starts_with(b"POST /v1/messages "));
                }
                let has_messages = body["messages"]
                    .as_array()
                    .is_some_and(|messages| !messages.is_empty());
                if has_messages {
                    tx.send(body).expect("record body");
                }
                let response = if anthropic {
                    r#"{"content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":5,"output_tokens":1}}"#
                } else {
                    "{\"message\":{\"role\":\"assistant\",\"content\":\"ok\"},\"done\":true}\n"
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                )
                .expect("write response");
                if has_messages {
                    break;
                }
            }
        });
        (url, rx)
    }

    /// Returns the system prompt the client built from `config` sends for one turn.
    fn sent_system_prompt(
        config: ProductionLlmConfig,
        input: Language,
        second_input: Option<Language>,
        output: Language,
        enforce_reply_language: bool,
    ) -> Value {
        let (url, bodies) = spawn_prompt_server(false);
        let config = match config {
            ProductionLlmConfig::Talos(talos) => {
                ProductionLlmConfig::Talos(Box::new(TalosConfig {
                    base_url: url,
                    ..*talos
                }))
            }
            ProductionLlmConfig::Ollama(ollama) => ProductionLlmConfig::Ollama(OllamaConfig {
                base_url: url,
                ..ollama
            }),
            ProductionLlmConfig::Translation(translation) => {
                ProductionLlmConfig::Translation(TranslationConfig {
                    base_url: url,
                    ..translation
                })
            }
        };
        let mut client = ProductionLlmClient::from_config(
            config,
            input,
            second_input,
            output,
            enforce_reply_language,
        )
        .expect("build client");
        client.warm_up().expect("warm up");
        let turn = TurnId::new(1);
        client
            .stream_response(
                turn,
                &[ChatMessage {
                    role: ChatRole::User,
                    content: "Where is the station?".to_owned(),
                }],
                &ActiveTurnCancel::with_active(turn),
                &mut |_| {},
            )
            .expect("turn succeeds");
        let body = bodies.recv().expect("chat body");
        assert_eq!(body["messages"][0]["role"], json!("system"));
        body["messages"][0]["content"].clone()
    }

    #[test]
    fn talos_and_ollama_send_the_reply_language_instruction_only_for_other_languages() {
        let vocabulary = vec!["Qwen".to_owned()];
        let talos = TalosConfig {
            vocabulary: vocabulary.clone(),
            ..TalosConfig::default()
        };
        let ollama = OllamaConfig {
            vocabulary,
            ..OllamaConfig::default()
        };
        let cases = [
            (
                talos.effective_system_prompt(),
                ProductionLlmConfig::Talos(Box::new(talos)),
            ),
            (
                ollama.effective_system_prompt(),
                ProductionLlmConfig::Ollama(ollama),
            ),
        ];
        for (prompt, config) in cases {
            for (input, second, output, needs_instruction) in [
                (Language::English, None, Language::English, false),
                (Language::English, None, Language::Japanese, true),
                (Language::Japanese, None, Language::English, true),
                (
                    Language::English,
                    Some(Language::Japanese),
                    Language::English,
                    true,
                ),
            ] {
                for enforce in [false, true] {
                    let expected = if enforce && needs_instruction {
                        format!(
                            "{prompt}\n\nWrite every reply in {}, whatever language the user speaks.",
                            output.english_name()
                        )
                    } else {
                        prompt.clone()
                    };
                    assert_eq!(
                        sent_system_prompt(config.clone(), input, second, output, enforce),
                        json!(expected),
                        "{input:?} / {second:?} / {output:?}, enforce={enforce}"
                    );
                }
            }
        }
    }

    #[test]
    fn anthropic_sends_the_app_prompt_with_optional_reply_language_instruction() {
        for enforce in [false, true] {
            let (url, bodies) = spawn_prompt_server(true);
            let config = TalosConfig {
                system_prompt: "Teach in English or Japanese as appropriate.".to_owned(),
                provider: TalosProvider::Anthropic(crate::llm::AnthropicProviderConfig {
                    model: "claude-fixture".to_owned(),
                    api_key: "test-key".to_owned(),
                    ..crate::llm::AnthropicProviderConfig::default()
                }),
                ..TalosConfig::default()
            };
            let mut expected = config.effective_system_prompt();
            if enforce {
                expected.push_str(
                    "\n\nWrite every reply in Japanese, whatever language the user speaks.",
                );
            }
            let client = ProductionLlmClient::from_config(
                ProductionLlmConfig::Talos(Box::new(config)),
                Language::English,
                Some(Language::Japanese),
                Language::Japanese,
                enforce,
            )
            .expect("build client");
            let ProductionLlmClient::Talos(client) = client else {
                panic!("expected Talos");
            };
            client
                .with_anthropic_base_url(url)
                .warm_up()
                .expect("warm up");
            let body = bodies
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("messages body");
            assert_eq!(body["system"][0]["text"], json!(expected));
        }
    }

    #[test]
    fn translation_client_reports_its_target_and_ollama_transport() {
        let config = ProductionLlmConfig::Translation(TranslationConfig::default());
        assert_eq!(config.model(), TranslationConfig::default().model);
        config.validate().expect("defaults are valid");
        let sent = sent_system_prompt(
            config.clone(),
            Language::English,
            None,
            Language::German,
            false,
        );
        assert!(
            sent.as_str()
                .is_some_and(|text| text.contains("repeated in German"))
        );

        let client = ProductionLlmClient::from_config(
            config,
            Language::English,
            None,
            Language::German,
            false,
        )
        .expect("build client");
        assert_eq!(client.backend(), LlmBackend::Ollama);
        assert_eq!(
            format_llm_startup_diagnostics(&client),
            [
                "llm_backend=translation target_language=German think=off num_ctx=default session_db=none"
            ]
        );
    }
}
