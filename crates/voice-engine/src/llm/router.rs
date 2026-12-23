//! Confidence-gated two-stage escalation routing and offline JSONL replay evaluation.
//!
//! Stage 1 ([`classify_fast_path`]) applies zero-latency deterministic rules for explicit
//! frontier cues and standalone conversational acknowledgements. Stage 2
//! ([`ConfidenceGatedRouter`]) delegates ambiguous utterances to a swappable [`BinaryClassifier`]
//! (such as [`OllamaBinaryClassifier`]), routing [`RouteDecision::Local`] only when prediction
//! confidence meets the configured threshold (default `0.90`) and failing open to
//! [`RouteDecision::Frontier`] on low confidence, malformed output, classifier error, or timeout.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use voice_core::ports::PortError;
use voice_core::{ChatMessage, ChatRole};

use super::ollama::{DEFAULT_KEEP_ALIVE, DEFAULT_OLLAMA_BASE_URL};
use crate::session_log::SessionLogRecord;

/// Default minimum confidence required to route an ambiguous turn to [`RouteDecision::Local`].
pub const DEFAULT_LOCAL_CONFIDENCE_THRESHOLD: f64 = 0.90;

/// Default bounded timeout for Stage 2 decision-model classification.
pub const DEFAULT_ROUTER_TIMEOUT: Duration = Duration::from_secs(3);

/// Hard upper bound on [`RouterConfig::timeout`].
pub const MAX_ROUTER_TIMEOUT: Duration = Duration::from_secs(30);

/// Default maximum number of trailing [`ChatMessage`] entries forwarded to a [`BinaryClassifier`].
pub const DEFAULT_MAX_RECENT_TURNS: usize = 6;

/// Default compact Ollama model tag used by [`OllamaBinaryClassifier`].
pub const DEFAULT_ROUTER_OLLAMA_MODEL: &str = "qwen3:4b";

/// Default TCP connection timeout for [`OllamaBinaryClassifier`].
pub const DEFAULT_ROUTER_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// Default HTTP read timeout for [`OllamaBinaryClassifier`].
pub const DEFAULT_ROUTER_READ_TIMEOUT: Duration = Duration::from_secs(5);

const MAX_ROUTER_RESPONSE_BODY_BYTES: usize = 64 * 1024;
const MAX_ROUTER_ERROR_BODY_BYTES: usize = 4 * 1024;
const MAX_EVAL_RECENT_TURNS: usize = 64;
const ROUTER_NUM_PREDICT: u32 = 128;

const FRONTIER_CUES: &[&[&str]] = &[
    &["ask", "sonnet"],
    &["ask", "claude"],
    &["dig", "into"],
    &["analyze"],
    &["run", "the", "script"],
];

const LOCAL_ACKNOWLEDGEMENTS: &[&[&str]] = &[
    &["thanks"],
    &["thank", "you"],
    &["got", "it"],
    &["makes", "sense"],
    &["repeat", "that"],
    &["okay"],
    &["sounds", "good"],
];

const ROUTER_SYSTEM_PROMPT: &str = "You are a strict binary escalation router for a voice assistant. Classify whether the user's latest utterance can be handled accurately by a local voice model (\"local\") or should escalate to a frontier model (\"frontier\"). Respond with ONLY a single JSON object of the form {\"route\":\"local\"|\"frontier\",\"confidence\":0.0..1.0,\"reason\":\"short explanation\"}. Do not include markdown or extra text.";

/// Target execution tier selected by an [`EscalationRouter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteDecision {
    /// Handle the turn with the local model.
    Local,
    /// Escalate the turn to the frontier model.
    Frontier,
}

impl fmt::Display for RouteDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local => f.write_str("local"),
            Self::Frontier => f.write_str("frontier"),
        }
    }
}

/// Origin of a [`RoutingOutcome`] produced by an [`EscalationRouter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteSource {
    /// Determined by Stage 1 deterministic rules in [`classify_fast_path`].
    FastPath,
    /// Accepted directly from the Stage 2 [`BinaryClassifier`].
    DecisionModel,
    /// Classifier predicted [`RouteDecision::Local`] below the confidence threshold, so routing failed open to [`RouteDecision::Frontier`].
    FailOpenLowConfidence,
    /// Classifier errored, returned invalid confidence, or timed out, so routing failed open to [`RouteDecision::Frontier`].
    FailOpenError,
    /// Routing was aborted cooperatively because `cancel_rx` fired.
    Cancelled,
}

impl fmt::Display for RouteSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FastPath => f.write_str("fast_path"),
            Self::DecisionModel => f.write_str("decision_model"),
            Self::FailOpenLowConfidence => f.write_str("fail_open_low_confidence"),
            Self::FailOpenError => f.write_str("fail_open_error"),
            Self::Cancelled => f.write_str("cancelled"),
        }
    }
}

/// Input context supplied to [`EscalationRouter::route`] and [`BinaryClassifier::classify`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingInput {
    /// Recognized user utterance to classify.
    pub utterance: String,
    /// Recent conversational messages preceding `utterance`.
    pub recent_turns: Vec<ChatMessage>,
    /// Optional concise summary of the active workspace or `AGENTS.md`.
    pub workspace_summary: Option<String>,
}

impl RoutingInput {
    /// Creates a [`RoutingInput`] for `utterance` with no prior turns or workspace summary.
    #[must_use]
    pub fn new(utterance: impl Into<String>) -> Self {
        Self {
            utterance: utterance.into(),
            recent_turns: Vec::new(),
            workspace_summary: None,
        }
    }

    /// Attaches recent conversation context to this routing input.
    #[must_use]
    pub fn with_recent_turns(mut self, recent_turns: Vec<ChatMessage>) -> Self {
        self.recent_turns = recent_turns;
        self
    }

    /// Attaches an optional workspace summary to this routing input.
    #[must_use]
    pub fn with_workspace_summary(mut self, summary: impl Into<String>) -> Self {
        self.workspace_summary = Some(summary.into());
        self
    }
}

/// Raw prediction returned by a Stage 2 [`BinaryClassifier`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClassifierPrediction {
    /// Predicted route tier.
    pub decision: RouteDecision,
    /// Classifier confidence score expected in `[0.0, 1.0]`.
    pub confidence: f64,
    /// Optional brief rationale supplied by the classifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Final decision returned by [`EscalationRouter::route`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingOutcome {
    /// Chosen execution tier.
    pub decision: RouteDecision,
    /// Stage or fallback mechanism that produced `decision`.
    pub source: RouteSource,
    /// Classifier confidence when available and valid.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    /// Optional diagnostic detail or classifier rationale.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl RoutingOutcome {
    const fn cancelled() -> Self {
        Self {
            decision: RouteDecision::Local,
            source: RouteSource::Cancelled,
            confidence: None,
            detail: None,
        }
    }

    const fn fail_open_error(reason: String) -> Self {
        Self {
            decision: RouteDecision::Frontier,
            source: RouteSource::FailOpenError,
            confidence: None,
            detail: Some(reason),
        }
    }
}

/// Policy configuration for [`ConfidenceGatedRouter`].
#[derive(Debug, Clone, PartialEq)]
pub struct RouterConfig {
    /// Minimum finite confidence in `(0.0, 1.0]` required to accept a [`RouteDecision::Local`] prediction.
    pub local_confidence_threshold: f64,
    /// Bounded timeout for Stage 2 classification (must be non-zero and `<= MAX_ROUTER_TIMEOUT`).
    pub timeout: Duration,
    /// Maximum number of trailing `recent_turns` messages forwarded to the classifier.
    pub max_recent_turns: usize,
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            local_confidence_threshold: DEFAULT_LOCAL_CONFIDENCE_THRESHOLD,
            timeout: DEFAULT_ROUTER_TIMEOUT,
            max_recent_turns: DEFAULT_MAX_RECENT_TURNS,
        }
    }
}

impl RouterConfig {
    /// Validates threshold and timeout bounds.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if `local_confidence_threshold` is `NaN`, infinite,
    /// `<= 0.0`, or `> 1.0`, or if `timeout` is zero or exceeds [`MAX_ROUTER_TIMEOUT`].
    pub fn validate(&self) -> Result<(), PortError> {
        if !self.local_confidence_threshold.is_finite()
            || self.local_confidence_threshold <= 0.0
            || self.local_confidence_threshold > 1.0
        {
            return Err(PortError::Failed(format!(
                "RouterConfig local_confidence_threshold must be finite and in (0.0, 1.0], got {}",
                self.local_confidence_threshold
            )));
        }
        if self.timeout.is_zero() || self.timeout > MAX_ROUTER_TIMEOUT {
            return Err(PortError::Failed(format!(
                "RouterConfig timeout must be non-zero and <= {}s, got {:?}",
                MAX_ROUTER_TIMEOUT.as_secs(),
                self.timeout
            )));
        }
        Ok(())
    }
}

/// Configuration for [`OllamaBinaryClassifier`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OllamaRouterConfig {
    /// Base HTTP URL of the local Ollama server (must start with `http://`).
    pub base_url: String,
    /// Compact Ollama model tag to invoke for binary routing classification.
    pub model: String,
    /// Keep-alive duration string passed to Ollama (for example `"15m"`).
    pub keep_alive: String,
    /// TCP connection timeout. Must be non-zero.
    pub connect_timeout: Duration,
    /// HTTP read timeout. Must be non-zero.
    pub read_timeout: Duration,
}

impl Default for OllamaRouterConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_OLLAMA_BASE_URL.to_owned(),
            model: DEFAULT_ROUTER_OLLAMA_MODEL.to_owned(),
            keep_alive: DEFAULT_KEEP_ALIVE.to_owned(),
            connect_timeout: DEFAULT_ROUTER_CONNECT_TIMEOUT,
            read_timeout: DEFAULT_ROUTER_READ_TIMEOUT,
        }
    }
}

impl OllamaRouterConfig {
    /// Validates endpoint URL, model tag, keep-alive string, and timeouts.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if `base_url` is not a plain `http://` URL with a
    /// non-empty host, contains any whitespace, includes a query string or fragment, if
    /// `model` or `keep_alive` is empty, or if any timeout is zero.
    pub fn validate(&self) -> Result<(), PortError> {
        let _url: Url = self.parse_validated_base_url()?;
        if self.model.trim().is_empty() {
            return Err(PortError::Failed(
                "OllamaRouterConfig model must not be empty".to_owned(),
            ));
        }
        if self.keep_alive.trim().is_empty() {
            return Err(PortError::Failed(
                "OllamaRouterConfig keep_alive must not be empty".to_owned(),
            ));
        }
        if self.connect_timeout.is_zero() {
            return Err(PortError::Failed(
                "OllamaRouterConfig connect_timeout must be non-zero".to_owned(),
            ));
        }
        if self.read_timeout.is_zero() {
            return Err(PortError::Failed(
                "OllamaRouterConfig read_timeout must be non-zero".to_owned(),
            ));
        }
        Ok(())
    }

    fn parse_validated_base_url(&self) -> Result<Url, PortError> {
        let raw_url = self.base_url.as_str();
        if raw_url.chars().any(char::is_whitespace) {
            return Err(PortError::Failed(
                "OllamaRouterConfig base_url must not contain whitespace".to_owned(),
            ));
        }
        let Some(after_scheme) = raw_url.strip_prefix("http://") else {
            return Err(PortError::Failed(
                "OllamaRouterConfig base_url must start with \"http://\"".to_owned(),
            ));
        };
        if after_scheme.starts_with(['/', '?', '#', ':']) {
            return Err(PortError::Failed(
                "OllamaRouterConfig base_url must contain a valid host".to_owned(),
            ));
        }
        let url = Url::parse(raw_url).map_err(|err| {
            PortError::Failed(format!("OllamaRouterConfig base_url is invalid: {err}"))
        })?;
        if url.scheme() != "http" || url.host_str().is_none_or(str::is_empty) {
            return Err(PortError::Failed(
                "OllamaRouterConfig base_url must contain a valid host".to_owned(),
            ));
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(PortError::Failed(
                "OllamaRouterConfig base_url must not contain a query string or fragment"
                    .to_owned(),
            ));
        }
        Ok(url)
    }

    fn chat_url(&self) -> Result<Url, PortError> {
        let mut url = self.parse_validated_base_url()?;
        let trimmed_path = url.path().trim_end_matches('/');
        let chat_path = format!("{trimmed_path}/api/chat");
        url.set_path(&chat_path);
        url.set_query(None);
        url.set_fragment(None);
        Ok(url)
    }
}

/// Stage 2 swappable binary classifier predicting `local` vs `frontier` with confidence.
#[async_trait]
pub trait BinaryClassifier: Send + Sync {
    /// Classifies `input` while observing cooperative cancellation on `cancel_rx`.
    async fn classify(
        &self,
        input: &RoutingInput,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<ClassifierPrediction, PortError>;
}

/// Two-stage escalation router deciding whether each turn stays local or escalates to frontier.
#[async_trait]
pub trait EscalationRouter: Send + Sync {
    /// Routes `input` while observing cooperative cancellation on `cancel_rx`.
    async fn route(&self, input: &RoutingInput, cancel_rx: watch::Receiver<bool>)
    -> RoutingOutcome;
}

/// Stage 1 deterministic fast-path classifier.
///
/// Normalizes casing and punctuation to space-separated alphanumeric tokens and checks explicit
/// frontier cues first (so they take precedence over acknowledgement prefixes), followed by
/// exact matches on short standalone conversational acknowledgements and backchannels.
#[must_use]
pub fn classify_fast_path(utterance: &str) -> Option<RouteDecision> {
    let normalized: String = utterance
        .to_lowercase()
        .chars()
        .map(|ch| if ch.is_alphanumeric() { ch } else { ' ' })
        .collect();
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    if tokens.is_empty() {
        return None;
    }

    if FRONTIER_CUES
        .iter()
        .any(|cue| tokens.windows(cue.len()).any(|window| window == *cue))
    {
        return Some(RouteDecision::Frontier);
    }

    if LOCAL_ACKNOWLEDGEMENTS.contains(&tokens.as_slice()) {
        return Some(RouteDecision::Local);
    }

    None
}

/// Confidence-gated [`EscalationRouter`] combining [`classify_fast_path`] and a [`BinaryClassifier`].
#[derive(Debug)]
pub struct ConfidenceGatedRouter<C> {
    classifier: C,
    config: RouterConfig,
}

impl<C> ConfidenceGatedRouter<C> {
    /// Validates `config` and constructs a [`ConfidenceGatedRouter`] wrapping `classifier`.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if [`RouterConfig::validate`] fails.
    pub fn new(classifier: C, config: RouterConfig) -> Result<Self, PortError> {
        config.validate()?;
        Ok(Self { classifier, config })
    }

    /// Returns the router's validated [`RouterConfig`].
    #[must_use]
    pub const fn config(&self) -> &RouterConfig {
        &self.config
    }

    /// Returns a shared reference to the wrapped [`BinaryClassifier`].
    #[must_use]
    pub const fn classifier(&self) -> &C {
        &self.classifier
    }

    fn bound_input(&self, input: &RoutingInput) -> RoutingInput {
        let recent_turns = if self.config.max_recent_turns == 0 {
            Vec::new()
        } else {
            let start = input
                .recent_turns
                .len()
                .saturating_sub(self.config.max_recent_turns);
            input
                .recent_turns
                .get(start..)
                .map_or_else(Vec::new, <[ChatMessage]>::to_vec)
        };
        RoutingInput {
            utterance: input.utterance.clone(),
            recent_turns,
            workspace_summary: input.workspace_summary.clone(),
        }
    }

    fn map_prediction(&self, prediction: ClassifierPrediction) -> RoutingOutcome {
        if !prediction.confidence.is_finite() || !(0.0..=1.0).contains(&prediction.confidence) {
            return RoutingOutcome::fail_open_error(format!(
                "classifier returned out-of-range confidence: {}",
                prediction.confidence
            ));
        }

        match prediction.decision {
            RouteDecision::Local => {
                if prediction.confidence >= self.config.local_confidence_threshold {
                    RoutingOutcome {
                        decision: RouteDecision::Local,
                        source: RouteSource::DecisionModel,
                        confidence: Some(prediction.confidence),
                        detail: prediction.reason,
                    }
                } else {
                    RoutingOutcome {
                        decision: RouteDecision::Frontier,
                        source: RouteSource::FailOpenLowConfidence,
                        confidence: Some(prediction.confidence),
                        detail: prediction.reason.or_else(|| {
                            Some(format!(
                                "local confidence {} below threshold {}",
                                prediction.confidence, self.config.local_confidence_threshold
                            ))
                        }),
                    }
                }
            }
            RouteDecision::Frontier => RoutingOutcome {
                decision: RouteDecision::Frontier,
                source: RouteSource::DecisionModel,
                confidence: Some(prediction.confidence),
                detail: prediction.reason,
            },
        }
    }
}

#[async_trait]
impl<C: BinaryClassifier> EscalationRouter for ConfidenceGatedRouter<C> {
    async fn route(
        &self,
        input: &RoutingInput,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> RoutingOutcome {
        if *cancel_rx.borrow_and_update() {
            return RoutingOutcome::cancelled();
        }

        if let Some(decision) = classify_fast_path(&input.utterance) {
            return RoutingOutcome {
                decision,
                source: RouteSource::FastPath,
                confidence: None,
                detail: None,
            };
        }

        let bounded_input = self.bound_input(input);
        let classify_cancel = cancel_rx.clone();
        let classify_fut = self.classifier.classify(&bounded_input, classify_cancel);
        let sleep_fut = tokio::time::sleep(self.config.timeout);

        tokio::select! {
            biased;
            () = wait_for_cancel(&mut cancel_rx) => RoutingOutcome::cancelled(),
            () = sleep_fut => RoutingOutcome::fail_open_error(format!(
                "classifier timed out after {}ms",
                self.config.timeout.as_millis()
            )),
            result = classify_fut => match result {
                Ok(prediction) => self.map_prediction(prediction),
                Err(PortError::Cancelled) => RoutingOutcome::cancelled(),
                Err(err) => {
                    if *cancel_rx.borrow_and_update() {
                        RoutingOutcome::cancelled()
                    } else {
                        RoutingOutcome::fail_open_error(err.to_string())
                    }
                }
            },
        }
    }
}

/// Non-streaming Ollama `/api/chat` implementation of [`BinaryClassifier`].
#[derive(Debug, Clone)]
pub struct OllamaBinaryClassifier {
    config: OllamaRouterConfig,
    chat_url: Url,
    http_client: Client,
}

impl OllamaBinaryClassifier {
    /// Validates `config` and constructs an [`OllamaBinaryClassifier`] using a `.no_proxy()` HTTP client.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if [`OllamaRouterConfig::validate`] fails or the HTTP
    /// client cannot be constructed.
    pub fn new(config: OllamaRouterConfig) -> Result<Self, PortError> {
        config.validate()?;
        let chat_url = config.chat_url()?;
        let http_client = Client::builder()
            .no_proxy()
            .connect_timeout(config.connect_timeout)
            .read_timeout(config.read_timeout)
            .build()
            .map_err(|err| {
                PortError::Failed(format!("failed to build router HTTP client: {err}"))
            })?;
        Ok(Self {
            config,
            chat_url,
            http_client,
        })
    }

    /// Returns the classifier's validated [`OllamaRouterConfig`].
    #[must_use]
    pub const fn config(&self) -> &OllamaRouterConfig {
        &self.config
    }
}

#[async_trait]
impl BinaryClassifier for OllamaBinaryClassifier {
    async fn classify(
        &self,
        input: &RoutingInput,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Result<ClassifierPrediction, PortError> {
        if *cancel_rx.borrow_and_update() {
            return Err(PortError::Cancelled);
        }

        let user_prompt = format_classifier_prompt(input);
        let request_body = OllamaRouterRequest {
            model: &self.config.model,
            messages: [
                OllamaWireMessage {
                    role: "system",
                    content: ROUTER_SYSTEM_PROMPT,
                },
                OllamaWireMessage {
                    role: "user",
                    content: &user_prompt,
                },
            ],
            stream: false,
            think: false,
            format: "json",
            keep_alive: &self.config.keep_alive,
            options: OllamaRouterOptions {
                temperature: 0.0,
                num_predict: ROUTER_NUM_PREDICT,
            },
        };

        let send_fut = self
            .http_client
            .post(self.chat_url.clone())
            .json(&request_body)
            .send();

        let mut response = tokio::select! {
            biased;
            () = wait_for_cancel(&mut cancel_rx) => return Err(PortError::Cancelled),
            res = send_fut => res.map_err(|err| map_reqwest_error(&err))?,
        };

        let status = response.status();
        if !status.is_success() {
            let snippet =
                read_limited_error_body(&mut response, MAX_ROUTER_ERROR_BODY_BYTES, &mut cancel_rx)
                    .await?;
            return Err(PortError::Failed(format!(
                "Ollama router returned HTTP {}: {snippet}",
                status.as_u16()
            )));
        }

        let body_bytes = read_bounded_body(
            &mut response,
            MAX_ROUTER_RESPONSE_BODY_BYTES,
            &mut cancel_rx,
        )
        .await?;
        let parsed: OllamaChatResponse = serde_json::from_slice(&body_bytes).map_err(|err| {
            PortError::Failed(format!("Ollama router returned invalid JSON: {err}"))
        })?;
        if let Some(error_msg) = parsed.error {
            return Err(PortError::Failed(format!(
                "Ollama router error: {error_msg}"
            )));
        }
        let content = parsed.message.map(|msg| msg.content).unwrap_or_default();
        parse_classifier_output(&content)
    }
}

/// Per-turn evaluation record emitted by [`evaluate_session_jsonl`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouterEvalTurn {
    /// Turn identifier read from `events.jsonl`.
    pub turn_id: u64,
    /// Trimmed `user_transcript` evaluated by the router.
    pub utterance: String,
    /// Routing outcome produced for this turn.
    pub outcome: RoutingOutcome,
    /// Expected label when provided in `expected_labels`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<RouteDecision>,
    /// Whether `outcome.decision` matched `expected`, when a label was provided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched: Option<bool>,
}

/// Aggregate offline replay evaluation report returned by [`evaluate_session_jsonl`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouterEvalReport {
    /// Total number of turns with non-empty `user_transcript` evaluated.
    pub evaluated_turns: usize,
    /// Number of turns routed to [`RouteDecision::Local`].
    pub local_count: usize,
    /// Number of turns routed to [`RouteDecision::Frontier`].
    pub frontier_count: usize,
    /// Number of turns resolved via [`RouteSource::FastPath`].
    pub fast_path_count: usize,
    /// Number of turns resolved via [`RouteSource::DecisionModel`].
    pub decision_model_count: usize,
    /// Number of turns resolved via [`RouteSource::FailOpenLowConfidence`].
    pub fail_open_low_confidence_count: usize,
    /// Number of turns resolved via [`RouteSource::FailOpenError`].
    pub fail_open_error_count: usize,
    /// Number of turns resolved via [`RouteSource::Cancelled`].
    pub cancelled_count: usize,
    /// Number of evaluated turns that had an entry in `expected_labels`.
    pub labeled_turns: usize,
    /// Number of labeled turns where `outcome.decision == expected`.
    pub correct_turns: usize,
    /// Classification accuracy across `labeled_turns`, or `None` when no labels were matched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accuracy: Option<f64>,
    /// Per-turn routing outcomes in chronological log order.
    pub turns: Vec<RouterEvalTurn>,
}

/// Replays a `voice-cli` `events.jsonl` session log through `router` for offline evaluation.
///
/// Skips `SessionStart`, `Transition`, and `Turn` records without a non-empty `user_transcript`,
/// maintains rolling `recent_turns` context across evaluated turns (bounded to
/// `MAX_EVAL_RECENT_TURNS`), and computes decision counts, source counts, per-turn outcomes, and
/// optional accuracy when `expected_labels` is provided.
///
/// # Errors
///
/// Returns [`PortError::Failed`] if `path` cannot be opened/read or contains malformed JSONL.
pub async fn evaluate_session_jsonl<R: EscalationRouter + ?Sized>(
    path: impl AsRef<Path>,
    router: &R,
    expected_labels: Option<&BTreeMap<u64, RouteDecision>>,
    workspace_summary: Option<&str>,
) -> Result<RouterEvalReport, PortError> {
    let path_ref = path.as_ref();
    let file = File::open(path_ref).map_err(|err| {
        PortError::Failed(format!(
            "failed to open session log `{}`: {err}",
            path_ref.display()
        ))
    })?;
    let reader = BufReader::new(file);
    let (_cancel_tx, cancel_rx) = watch::channel(false);

    let mut report = RouterEvalReport {
        evaluated_turns: 0,
        local_count: 0,
        frontier_count: 0,
        fast_path_count: 0,
        decision_model_count: 0,
        fail_open_low_confidence_count: 0,
        fail_open_error_count: 0,
        cancelled_count: 0,
        labeled_turns: 0,
        correct_turns: 0,
        accuracy: None,
        turns: Vec::new(),
    };
    let mut recent_turns: Vec<ChatMessage> = Vec::new();
    let mut line_number: usize = 0;

    for line_result in reader.lines() {
        line_number = line_number.saturating_add(1);
        let line = line_result.map_err(|err| {
            PortError::Failed(format!(
                "failed to read `{}` line {line_number}: {err}",
                path_ref.display()
            ))
        })?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let record: SessionLogRecord = serde_json::from_str(trimmed).map_err(|err| {
            PortError::Failed(format!(
                "malformed session log JSON in `{}` line {line_number}: {err}",
                path_ref.display()
            ))
        })?;

        let turn_report = match record {
            SessionLogRecord::SessionStart { .. }
            | SessionLogRecord::Transition { .. }
            | SessionLogRecord::McpConnect { .. } => continue,
            SessionLogRecord::Turn {
                report: turn_report,
            } => turn_report,
        };

        let Some(utterance) = turn_report
            .user_transcript
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };

        let input = RoutingInput {
            utterance: utterance.clone(),
            recent_turns: recent_turns.clone(),
            workspace_summary: workspace_summary.map(str::to_owned),
        };
        let outcome = router.route(&input, cancel_rx.clone()).await;

        record_eval_turn(
            &mut report,
            turn_report.turn_id,
            &utterance,
            outcome,
            expected_labels,
        );
        append_eval_recent_turns(
            &mut recent_turns,
            utterance,
            turn_report.assistant_text.as_deref(),
        );
    }

    if report.labeled_turns > 0 {
        let correct_u32 = u32::try_from(report.correct_turns).unwrap_or(u32::MAX);
        let labeled_u32 = u32::try_from(report.labeled_turns).unwrap_or(u32::MAX);
        report.accuracy = Some(f64::from(correct_u32) / f64::from(labeled_u32));
    }

    Ok(report)
}

fn record_eval_turn(
    report: &mut RouterEvalReport,
    turn_id: u64,
    utterance: &str,
    outcome: RoutingOutcome,
    expected_labels: Option<&BTreeMap<u64, RouteDecision>>,
) {
    report.evaluated_turns = report.evaluated_turns.saturating_add(1);
    match outcome.decision {
        RouteDecision::Local => report.local_count = report.local_count.saturating_add(1),
        RouteDecision::Frontier => {
            report.frontier_count = report.frontier_count.saturating_add(1);
        }
    }
    match outcome.source {
        RouteSource::FastPath => {
            report.fast_path_count = report.fast_path_count.saturating_add(1);
        }
        RouteSource::DecisionModel => {
            report.decision_model_count = report.decision_model_count.saturating_add(1);
        }
        RouteSource::FailOpenLowConfidence => {
            report.fail_open_low_confidence_count =
                report.fail_open_low_confidence_count.saturating_add(1);
        }
        RouteSource::FailOpenError => {
            report.fail_open_error_count = report.fail_open_error_count.saturating_add(1);
        }
        RouteSource::Cancelled => {
            report.cancelled_count = report.cancelled_count.saturating_add(1);
        }
    }

    let expected = expected_labels.and_then(|labels| labels.get(&turn_id).copied());
    let matched = expected.map(|exp| {
        let is_match = outcome.decision == exp;
        report.labeled_turns = report.labeled_turns.saturating_add(1);
        if is_match {
            report.correct_turns = report.correct_turns.saturating_add(1);
        }
        is_match
    });

    report.turns.push(RouterEvalTurn {
        turn_id,
        utterance: utterance.to_owned(),
        outcome,
        expected,
        matched,
    });
}

fn append_eval_recent_turns(
    recent_turns: &mut Vec<ChatMessage>,
    utterance: String,
    assistant_text: Option<&str>,
) {
    recent_turns.push(ChatMessage::user(utterance));
    if let Some(assistant) = assistant_text
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        recent_turns.push(ChatMessage::assistant(assistant.to_owned()));
    }
    let excess = recent_turns.len().saturating_sub(MAX_EVAL_RECENT_TURNS);
    if excess > 0 {
        drop(recent_turns.drain(..excess));
    }
}

async fn wait_for_cancel(cancel_rx: &mut watch::Receiver<bool>) {
    while !*cancel_rx.borrow_and_update() {
        if cancel_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn format_classifier_prompt(input: &RoutingInput) -> String {
    let mut prompt = String::new();
    if let Some(summary) = input
        .workspace_summary
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        let _summary_res: fmt::Result = writeln!(prompt, "Workspace summary:\n{summary}\n");
    }
    if !input.recent_turns.is_empty() {
        let _header_res: fmt::Result = writeln!(prompt, "Recent turns:");
        for msg in &input.recent_turns {
            let role = match msg.role {
                ChatRole::User => "user",
                ChatRole::Assistant => "assistant",
            };
            let _msg_res: fmt::Result = writeln!(prompt, "{role}: {}", msg.content);
        }
        prompt.push('\n');
    }
    let _utt_res: fmt::Result = write!(prompt, "Latest utterance:\n{}", input.utterance);
    prompt
}

fn map_reqwest_error(err: &reqwest::Error) -> PortError {
    if err.is_connect() {
        PortError::Unavailable(format!("Ollama router unavailable: {err}"))
    } else {
        PortError::Failed(format!("Ollama router HTTP error: {err}"))
    }
}

async fn read_bounded_body(
    response: &mut reqwest::Response,
    limit: usize,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<Vec<u8>, PortError> {
    let mut buf = Vec::new();
    loop {
        let maybe_chunk = tokio::select! {
            biased;
            () = wait_for_cancel(cancel_rx) => return Err(PortError::Cancelled),
            chunk = response.chunk() => chunk.map_err(|err| map_reqwest_error(&err))?,
        };
        let Some(chunk) = maybe_chunk else {
            break;
        };
        let next_len = buf.len().saturating_add(chunk.len());
        if next_len > limit {
            return Err(PortError::Failed(format!(
                "Ollama router response exceeded {limit} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn read_limited_error_body(
    response: &mut reqwest::Response,
    limit: usize,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<String, PortError> {
    let mut buf = Vec::new();
    loop {
        let maybe_chunk = tokio::select! {
            biased;
            () = wait_for_cancel(cancel_rx) => return Err(PortError::Cancelled),
            chunk = response.chunk() => chunk,
        };
        let Ok(Some(chunk)) = maybe_chunk else {
            break;
        };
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
    Ok(String::from_utf8_lossy(&buf).trim().to_owned())
}

fn strip_markdown_code_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```")
        && let Some(inner) = rest.strip_suffix("```")
    {
        let stripped = inner.trim();
        if let Some(after_lang) = stripped.strip_prefix("json")
            && after_lang.starts_with(char::is_whitespace)
        {
            return after_lang.trim();
        }
        return stripped;
    }
    trimmed
}

fn parse_classifier_output(content: &str) -> Result<ClassifierPrediction, PortError> {
    let json_text = strip_markdown_code_fence(content);
    if json_text.is_empty() {
        return Err(PortError::Failed(
            "Ollama router returned empty classification content".to_owned(),
        ));
    }
    if !json_text.starts_with('{') {
        return Err(PortError::Failed(
            "Ollama router classification JSON must be an object with named fields".to_owned(),
        ));
    }
    let raw: RawClassifierOutput = serde_json::from_str(json_text).map_err(|err| {
        PortError::Failed(format!(
            "Ollama router returned malformed classification JSON: {err}"
        ))
    })?;
    let decision = match raw.route.trim().to_ascii_lowercase().as_str() {
        "local" => RouteDecision::Local,
        "frontier" => RouteDecision::Frontier,
        other => {
            return Err(PortError::Failed(format!(
                "Ollama router returned unknown route `{other}`"
            )));
        }
    };
    if !raw.confidence.is_finite() || !(0.0..=1.0).contains(&raw.confidence) {
        return Err(PortError::Failed(format!(
            "Ollama router returned out-of-range confidence: {}",
            raw.confidence
        )));
    }
    Ok(ClassifierPrediction {
        decision,
        confidence: raw.confidence,
        reason: raw.reason,
    })
}

#[derive(Serialize)]
struct OllamaRouterRequest<'a> {
    model: &'a str,
    messages: [OllamaWireMessage<'a>; 2],
    stream: bool,
    think: bool,
    format: &'a str,
    keep_alive: &'a str,
    options: OllamaRouterOptions,
}

#[derive(Serialize)]
struct OllamaWireMessage<'a> {
    role: &'static str,
    content: &'a str,
}

#[derive(Serialize)]
struct OllamaRouterOptions {
    temperature: f64,
    num_predict: u32,
}

#[derive(Deserialize)]
struct OllamaChatResponse {
    message: Option<OllamaChatMessage>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct OllamaChatMessage {
    content: String,
}

#[derive(Deserialize)]
struct RawClassifierOutput {
    route: String,
    confidence: f64,
    #[serde(default)]
    reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;

    use serde_json::{Value, json};
    use tempfile::tempdir;
    use tokio::sync::oneshot;
    use voice_core::{TurnId, TurnOutcome, TurnTimings};

    use super::*;
    use crate::session_log::{LoggedSessionState, SessionLogWriter};
    use crate::telemetry::TurnReport;

    struct StubClassifier {
        calls: AtomicUsize,
        last_input: Mutex<Option<RoutingInput>>,
        response: Mutex<Result<ClassifierPrediction, PortError>>,
        delay: Duration,
    }

    impl StubClassifier {
        fn returning(result: Result<ClassifierPrediction, PortError>) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                last_input: Mutex::new(None),
                response: Mutex::new(result),
                delay: Duration::ZERO,
            }
        }

        fn with_delay(result: Result<ClassifierPrediction, PortError>, delay: Duration) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                last_input: Mutex::new(None),
                response: Mutex::new(result),
                delay,
            }
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn captured_input(&self) -> Option<RoutingInput> {
            self.last_input.lock().expect("lock last_input").clone()
        }
    }

    #[async_trait]
    impl BinaryClassifier for StubClassifier {
        async fn classify(
            &self,
            input: &RoutingInput,
            _cancel_rx: watch::Receiver<bool>,
        ) -> Result<ClassifierPrediction, PortError> {
            let _prev: usize = self.calls.fetch_add(1, Ordering::SeqCst);
            *self.last_input.lock().expect("lock last_input") = Some(input.clone());
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            self.response.lock().expect("lock response").clone()
        }
    }

    struct RecordingRouter {
        seen_inputs: Mutex<Vec<RoutingInput>>,
        decisions: Vec<RoutingOutcome>,
    }

    impl RecordingRouter {
        fn new(decisions: Vec<RoutingOutcome>) -> Self {
            Self {
                seen_inputs: Mutex::new(Vec::new()),
                decisions,
            }
        }

        fn inputs(&self) -> Vec<RoutingInput> {
            self.seen_inputs.lock().expect("lock seen_inputs").clone()
        }
    }

    #[async_trait]
    impl EscalationRouter for RecordingRouter {
        async fn route(
            &self,
            input: &RoutingInput,
            _cancel_rx: watch::Receiver<bool>,
        ) -> RoutingOutcome {
            let mut guard = self.seen_inputs.lock().expect("lock seen_inputs");
            let idx = guard.len();
            guard.push(input.clone());
            self.decisions.get(idx).cloned().unwrap_or(RoutingOutcome {
                decision: RouteDecision::Frontier,
                source: RouteSource::FailOpenError,
                confidence: None,
                detail: Some("missing stub decision".to_owned()),
            })
        }
    }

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

    fn write_raw_response(stream: &mut TcpStream, status: &str, body: &[u8]) {
        let hdr = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(hdr.as_bytes()).expect("write headers");
        stream.write_all(body).expect("write body");
        stream.flush().expect("flush response");
    }

    fn write_json_response(stream: &mut TcpStream, status: &str, body: &Value) {
        let bytes = serde_json::to_vec(body).expect("serialize response JSON");
        write_raw_response(stream, status, &bytes);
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

    #[test]
    fn router_config_default_and_validation() {
        let default = RouterConfig::default();
        assert!(
            (default.local_confidence_threshold - 0.90).abs() < f64::EPSILON,
            "default threshold must be 0.90"
        );
        assert!(
            !default.timeout.is_zero() && default.timeout <= MAX_ROUTER_TIMEOUT,
            "default timeout must be non-zero and bounded"
        );
        assert!(default.validate().is_ok(), "default config is valid");

        for bad_threshold in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -0.1, 1.01] {
            let cfg = RouterConfig {
                local_confidence_threshold: bad_threshold,
                ..RouterConfig::default()
            };
            assert!(
                matches!(cfg.validate(), Err(PortError::Failed(_))),
                "invalid threshold {bad_threshold} must fail validation"
            );
        }

        for bad_timeout in [
            Duration::ZERO,
            MAX_ROUTER_TIMEOUT.saturating_add(Duration::from_millis(1)),
        ] {
            let cfg = RouterConfig {
                timeout: bad_timeout,
                ..RouterConfig::default()
            };
            assert!(
                matches!(cfg.validate(), Err(PortError::Failed(_))),
                "invalid timeout {bad_timeout:?} must fail validation"
            );
        }

        let min_valid = RouterConfig {
            local_confidence_threshold: 1.0,
            timeout: MAX_ROUTER_TIMEOUT,
            max_recent_turns: 0,
        };
        assert!(min_valid.validate().is_ok(), "upper boundary config valid");
    }

    #[test]
    fn ollama_router_config_validation() {
        let default = OllamaRouterConfig::default();
        assert!(default.validate().is_ok(), "default ollama config valid");

        let bad_cases = [
            "https://127.0.0.1:11434",
            "http://",
            "http:///api/chat",
            "http://:11434",
            "http://127.0.0.1:11434 /api",
            " http://localhost:11434 ",
            " http://127.0.0.1:11434",
            "http://127.0.0.1:11434 ",
            "http://?model=x",
            "http://#frag",
            "http://localhost:11434?model=x",
            "http://localhost:11434#frag",
        ];
        for bad_url in bad_cases {
            let cfg = OllamaRouterConfig {
                base_url: bad_url.to_owned(),
                ..OllamaRouterConfig::default()
            };
            assert!(
                matches!(cfg.validate(), Err(PortError::Failed(_))),
                "expected validate() failure for base_url {bad_url:?}"
            );
            assert!(
                matches!(OllamaBinaryClassifier::new(cfg), Err(PortError::Failed(_))),
                "expected new() failure for base_url {bad_url:?}"
            );
        }

        let bad_meta = [
            OllamaRouterConfig {
                model: "   ".to_owned(),
                ..OllamaRouterConfig::default()
            },
            OllamaRouterConfig {
                keep_alive: String::new(),
                ..OllamaRouterConfig::default()
            },
            OllamaRouterConfig {
                connect_timeout: Duration::ZERO,
                ..OllamaRouterConfig::default()
            },
            OllamaRouterConfig {
                read_timeout: Duration::ZERO,
                ..OllamaRouterConfig::default()
            },
        ];
        for cfg in bad_meta {
            assert!(
                matches!(cfg.validate(), Err(PortError::Failed(_))),
                "expected validation failure for {cfg:?}"
            );
        }

        for (base_url, expected_chat_url) in [
            ("http://127.0.0.1:11434", "http://127.0.0.1:11434/api/chat"),
            ("http://127.0.0.1:11434/", "http://127.0.0.1:11434/api/chat"),
            (
                "http://127.0.0.1:11434/ollama/",
                "http://127.0.0.1:11434/ollama/api/chat",
            ),
        ] {
            let cfg = OllamaRouterConfig {
                base_url: base_url.to_owned(),
                ..OllamaRouterConfig::default()
            };
            let built = cfg.chat_url().expect("valid chat_url");
            assert_eq!(
                built.as_str(),
                expected_chat_url,
                "chat_url mismatch for {base_url}"
            );
        }
    }

    #[test]
    fn fast_path_frontier_cues_normalization_precedence_and_word_boundaries() {
        for cue in [
            "Ask Sonnet about this trade-off!",
            "ask, CLAUDE what changed.",
            "Can you DIG INTO the latency spike?",
            "Please ANALYZE the Q4 numbers.",
            "run the script for revenue!",
            "Thanks, now ask Sonnet to summarize it.",
            "Okay, dig into that error log.",
        ] {
            assert_eq!(
                classify_fast_path(cue),
                Some(RouteDecision::Frontier),
                "expected Frontier fast path for `{cue}`"
            );
        }

        assert_eq!(
            classify_fast_path("We reanalyzed the summary earlier"),
            None,
            "partial word match must not trigger analyze cue"
        );
    }

    #[test]
    fn fast_path_local_acknowledgements_and_no_false_positives() {
        for ack in [
            "Thanks!",
            "thank you.",
            "Got it!",
            "Makes sense.",
            "Repeat that?",
            "okay!",
            "Sounds good!",
        ] {
            assert_eq!(
                classify_fast_path(ack),
                Some(RouteDecision::Local),
                "expected Local fast path for `{ack}`"
            );
        }

        for ambiguous in [
            "",
            "   ",
            "!!!",
            "Thanks, can you compare our unit economics against last quarter?",
            "Okay, why did the deployment stall on step three?",
            "Sounds good, what are the top three risks in this rollout?",
        ] {
            assert_eq!(
                classify_fast_path(ambiguous),
                None,
                "expected None for non-standalone utterance `{ambiguous}`"
            );
        }
    }

    #[tokio::test]
    async fn confidence_gated_router_fast_path_bypasses_classifier_and_bounds_recent_turns() {
        let stub = StubClassifier::returning(Ok(ClassifierPrediction {
            decision: RouteDecision::Local,
            confidence: 0.95,
            reason: Some("simple follow-up".to_owned()),
        }));
        let router = ConfidenceGatedRouter::new(
            stub,
            RouterConfig {
                max_recent_turns: 2,
                ..RouterConfig::default()
            },
        )
        .expect("build router");
        let (_tx, rx) = watch::channel(false);

        let local_fast = router
            .route(&RoutingInput::new("Thanks!"), rx.clone())
            .await;
        assert_eq!(local_fast.decision, RouteDecision::Local, "fast local");
        assert_eq!(local_fast.source, RouteSource::FastPath, "fast source");
        assert_eq!(
            router.classifier().call_count(),
            0,
            "fast path bypasses classifier"
        );

        let frontier_fast = router
            .route(&RoutingInput::new("Okay, ask Claude!"), rx.clone())
            .await;
        assert_eq!(
            frontier_fast.decision,
            RouteDecision::Frontier,
            "fast frontier"
        );
        assert_eq!(frontier_fast.source, RouteSource::FastPath, "fast source");
        assert_eq!(
            router.classifier().call_count(),
            0,
            "frontier fast path bypasses classifier"
        );

        let input = RoutingInput::new("What about the staging cache?")
            .with_recent_turns(vec![
                ChatMessage::user("first"),
                ChatMessage::assistant("second"),
                ChatMessage::user("third"),
                ChatMessage::assistant("fourth"),
            ])
            .with_workspace_summary("voice-agent-poc");
        let outcome = router.route(&input, rx).await;
        assert_eq!(outcome.decision, RouteDecision::Local, "high conf local");
        assert_eq!(
            outcome.source,
            RouteSource::DecisionModel,
            "decision model source"
        );
        assert_eq!(router.classifier().call_count(), 1, "classifier called");

        let captured = router
            .classifier()
            .captured_input()
            .expect("captured input");
        assert_eq!(
            captured.recent_turns,
            vec![ChatMessage::user("third"), ChatMessage::assistant("fourth"),],
            "recent_turns bounded to trailing max_recent_turns"
        );
        assert_eq!(
            captured.workspace_summary.as_deref(),
            Some("voice-agent-poc"),
            "workspace_summary preserved"
        );
    }

    #[tokio::test]
    async fn confidence_gated_router_threshold_boundaries_0899_vs_090() {
        let (_tx, rx) = watch::channel(false);

        let at_threshold = ConfidenceGatedRouter::new(
            StubClassifier::returning(Ok(ClassifierPrediction {
                decision: RouteDecision::Local,
                confidence: 0.90,
                reason: None,
            })),
            RouterConfig::default(),
        )
        .expect("build router");
        let ok_outcome = at_threshold
            .route(&RoutingInput::new("What time is standup?"), rx.clone())
            .await;
        assert_eq!(
            ok_outcome.decision,
            RouteDecision::Local,
            "0.90 stays Local"
        );
        assert_eq!(
            ok_outcome.source,
            RouteSource::DecisionModel,
            "0.90 accepted by DecisionModel"
        );
        assert_eq!(ok_outcome.confidence, Some(0.90), "confidence preserved");

        let below_threshold = ConfidenceGatedRouter::new(
            StubClassifier::returning(Ok(ClassifierPrediction {
                decision: RouteDecision::Local,
                confidence: 0.899,
                reason: None,
            })),
            RouterConfig::default(),
        )
        .expect("build router");
        let low_outcome = below_threshold
            .route(
                &RoutingInput::new("Should we refactor this module?"),
                rx.clone(),
            )
            .await;
        assert_eq!(
            low_outcome.decision,
            RouteDecision::Frontier,
            "0.899 fails open to Frontier"
        );
        assert_eq!(
            low_outcome.source,
            RouteSource::FailOpenLowConfidence,
            "source marks low confidence fail-open"
        );
        assert_eq!(low_outcome.confidence, Some(0.899), "confidence preserved");

        let zero_local = ConfidenceGatedRouter::new(
            StubClassifier::returning(Ok(ClassifierPrediction {
                decision: RouteDecision::Local,
                confidence: 0.0,
                reason: None,
            })),
            RouterConfig::default(),
        )
        .expect("build router");
        let zero_outcome = zero_local
            .route(&RoutingInput::new("What happened yesterday?"), rx.clone())
            .await;
        assert_eq!(
            zero_outcome.decision,
            RouteDecision::Frontier,
            "0.0 local fails open"
        );
        assert_eq!(
            zero_outcome.source,
            RouteSource::FailOpenLowConfidence,
            "0.0 marks low confidence"
        );

        let frontier_low = ConfidenceGatedRouter::new(
            StubClassifier::returning(Ok(ClassifierPrediction {
                decision: RouteDecision::Frontier,
                confidence: 0.65,
                reason: Some("needs reasoning".to_owned()),
            })),
            RouterConfig::default(),
        )
        .expect("build router");
        let frontier_outcome = frontier_low
            .route(
                &RoutingInput::new("How do these two services interact?"),
                rx,
            )
            .await;
        assert_eq!(
            frontier_outcome.decision,
            RouteDecision::Frontier,
            "frontier prediction stays Frontier"
        );
        assert_eq!(
            frontier_outcome.source,
            RouteSource::DecisionModel,
            "valid frontier prediction accepted directly"
        );
    }

    #[tokio::test]
    async fn confidence_gated_router_fail_open_on_errors_invalid_confidence_and_timeout() {
        let (_tx, rx) = watch::channel(false);

        for err in [
            PortError::Failed("bad json".to_owned()),
            PortError::Unavailable("down".to_owned()),
        ] {
            let router = ConfidenceGatedRouter::new(
                StubClassifier::returning(Err(err)),
                RouterConfig::default(),
            )
            .expect("build router");
            let outcome = router
                .route(&RoutingInput::new("Compare the two plans"), rx.clone())
                .await;
            assert_eq!(
                outcome.decision,
                RouteDecision::Frontier,
                "error fails open to Frontier"
            );
            assert_eq!(
                outcome.source,
                RouteSource::FailOpenError,
                "source is FailOpenError"
            );
        }

        for bad_conf in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.01, 1.01] {
            let router = ConfidenceGatedRouter::new(
                StubClassifier::returning(Ok(ClassifierPrediction {
                    decision: RouteDecision::Local,
                    confidence: bad_conf,
                    reason: None,
                })),
                RouterConfig::default(),
            )
            .expect("build router");
            let outcome = router
                .route(&RoutingInput::new("Explain this stack trace"), rx.clone())
                .await;
            assert_eq!(
                outcome.decision,
                RouteDecision::Frontier,
                "invalid confidence {bad_conf} fails open"
            );
            assert_eq!(
                outcome.source,
                RouteSource::FailOpenError,
                "invalid confidence {bad_conf} reports FailOpenError"
            );
            assert_eq!(outcome.confidence, None, "invalid confidence dropped");
        }

        let slow_router = ConfidenceGatedRouter::new(
            StubClassifier::with_delay(
                Ok(ClassifierPrediction {
                    decision: RouteDecision::Local,
                    confidence: 0.99,
                    reason: None,
                }),
                Duration::from_millis(500),
            ),
            RouterConfig {
                timeout: Duration::from_millis(40),
                ..RouterConfig::default()
            },
        )
        .expect("build slow router");
        let timeout_outcome = slow_router
            .route(&RoutingInput::new("Check the rollout status"), rx)
            .await;
        assert_eq!(
            timeout_outcome.decision,
            RouteDecision::Frontier,
            "timeout fails open to Frontier"
        );
        assert_eq!(
            timeout_outcome.source,
            RouteSource::FailOpenError,
            "timeout source is FailOpenError"
        );
    }

    #[tokio::test]
    async fn confidence_gated_router_cooperative_cancellation() {
        let router = ConfidenceGatedRouter::new(
            StubClassifier::with_delay(
                Ok(ClassifierPrediction {
                    decision: RouteDecision::Local,
                    confidence: 0.99,
                    reason: None,
                }),
                Duration::from_secs(5),
            ),
            RouterConfig {
                timeout: Duration::from_secs(5),
                ..RouterConfig::default()
            },
        )
        .expect("build router");

        let (pre_tx, pre_rx) = watch::channel(true);
        let pre_outcome = router.route(&RoutingInput::new("Thanks!"), pre_rx).await;
        assert_eq!(
            pre_outcome.source,
            RouteSource::Cancelled,
            "pre-cancelled skips Stage 1 fast path"
        );
        assert_eq!(
            router.classifier().call_count(),
            0,
            "pre-cancelled never calls classifier"
        );
        drop(pre_tx);

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let cancel_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let _send_res: Result<(), watch::error::SendError<bool>> = cancel_tx.send(true);
        });
        let mid_outcome = router
            .route(
                &RoutingInput::new("Tell me about the latest build"),
                cancel_rx,
            )
            .await;
        cancel_task.await.expect("cancel task joins");
        assert_eq!(
            mid_outcome.source,
            RouteSource::Cancelled,
            "mid-flight cancel returns Cancelled promptly"
        );
    }

    fn handle_ollama_mock_request(
        idx: usize,
        mut stream: TcpStream,
        captured_req: &Mutex<Option<(String, Value)>>,
    ) {
        let (req_line, req_body) = read_http_request(&mut stream);
        let (status, body) = match idx {
            0 => {
                *captured_req.lock().expect("lock captured_req") = Some((req_line, req_body));
                (
                    "200 OK",
                    json!({
                        "message": {
                            "content": "{\"route\":\"local\",\"confidence\":0.94,\"reason\":\"simple status check\"}"
                        }
                    }),
                )
            }
            1 => (
                "200 OK",
                json!({
                    "message": {
                        "content": "```json\n{\"route\":\"FRONTIER\",\"confidence\":0.72,\"reason\":\"needs analysis\"}\n```"
                    }
                }),
            ),
            2 => ("200 OK", json!({ "message": { "content": "not json" } })),
            3 => (
                "200 OK",
                json!({
                    "message": { "content": "{\"route\":\"hybrid\",\"confidence\":0.5}" }
                }),
            ),
            4 => (
                "200 OK",
                json!({
                    "message": { "content": "{\"route\":\"local\",\"confidence\":1.5}" }
                }),
            ),
            5 => ("500 Internal Server Error", json!({ "error": "boom" })),
            6 => ("200 OK", json!({ "error": "model failed to load" })),
            _ => panic!("unexpected request index {idx}"),
        };
        write_json_response(&mut stream, status, &body);
    }

    #[tokio::test]
    async fn ollama_binary_classifier_loopback_http_success_and_failures() {
        let captured_req = Arc::new(Mutex::new(None::<(String, Value)>));
        let captured_req_srv = Arc::clone(&captured_req);
        let (url, handle) = spawn_loopback_server(7, move |idx, stream| {
            handle_ollama_mock_request(idx, stream, &captured_req_srv);
        });

        let classifier = OllamaBinaryClassifier::new(OllamaRouterConfig {
            base_url: url,
            ..OllamaRouterConfig::default()
        })
        .expect("build ollama classifier");
        let (_tx, rx) = watch::channel(false);

        let pred0 = classifier
            .classify(
                &RoutingInput::new("How is the weather?")
                    .with_recent_turns(vec![ChatMessage::user("hi")])
                    .with_workspace_summary("repo summary"),
                rx.clone(),
            )
            .await
            .expect("valid JSON prediction");
        assert_eq!(pred0.decision, RouteDecision::Local, "parsed local");
        assert!(
            (pred0.confidence - 0.94).abs() < f64::EPSILON,
            "parsed confidence"
        );
        let (req_line, req_body) = captured_req
            .lock()
            .expect("lock captured_req")
            .clone()
            .expect("captured request");
        assert!(
            req_line.starts_with("POST /api/chat "),
            "request hits POST /api/chat"
        );
        assert_eq!(
            req_body.get("stream"),
            Some(&Value::Bool(false)),
            "stream must be false"
        );
        assert_eq!(
            req_body.get("think"),
            Some(&Value::Bool(false)),
            "think must be false"
        );
        assert_eq!(
            req_body.get("format"),
            Some(&Value::String("json".to_owned())),
            "format must be json"
        );

        let pred1 = classifier
            .classify(&RoutingInput::new("Compare architectures"), rx.clone())
            .await
            .expect("fenced JSON prediction");
        assert_eq!(pred1.decision, RouteDecision::Frontier, "parsed frontier");

        for expected_err_idx in 2..7 {
            let err = classifier
                .classify(&RoutingInput::new("Check this"), rx.clone())
                .await;
            assert!(
                matches!(err, Err(PortError::Failed(_))),
                "request {expected_err_idx} must return PortError::Failed, got {err:?}"
            );
        }
        handle.join().expect("server thread joins");
    }

    #[tokio::test]
    async fn ollama_binary_classifier_oversized_response_and_cancel() {
        let (_tx, rx) = watch::channel(false);

        let (oversized_url, oversized_handle) = spawn_loopback_server(1, |_idx, mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            let big = vec![b'a'; MAX_ROUTER_RESPONSE_BODY_BYTES.saturating_add(16)];
            write_raw_response(&mut stream, "200 OK", &big);
        });
        let oversized_classifier = OllamaBinaryClassifier::new(OllamaRouterConfig {
            base_url: oversized_url,
            ..OllamaRouterConfig::default()
        })
        .expect("build oversized classifier");
        let oversized_res = oversized_classifier
            .classify(&RoutingInput::new("Check size limit"), rx)
            .await;
        assert!(
            matches!(oversized_res, Err(PortError::Failed(_))),
            "oversized body must fail closed"
        );
        oversized_handle.join().expect("oversized server joins");

        let (received_tx, received_rx) = oneshot::channel::<()>();
        let received_tx = Arc::new(Mutex::new(Some(received_tx)));
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (stalled_url, stalled_handle) = spawn_loopback_server(1, move |_idx, mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            if let Some(tx) = received_tx.lock().expect("lock received_tx").take() {
                let _ack: Result<(), ()> = tx.send(());
            }
            let _stopped: Result<(), mpsc::RecvTimeoutError> =
                stop_rx.recv_timeout(Duration::from_secs(5));
        });
        let stalled_classifier = OllamaBinaryClassifier::new(OllamaRouterConfig {
            base_url: stalled_url,
            read_timeout: Duration::from_secs(5),
            ..OllamaRouterConfig::default()
        })
        .expect("build stalled classifier");
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let cancel_sender = tokio::spawn(async move {
            received_rx.await.expect("server received request");
            let _send_res: Result<(), watch::error::SendError<bool>> = cancel_tx.send(true);
        });
        let cancel_res = stalled_classifier
            .classify(&RoutingInput::new("Should cancel promptly"), cancel_rx)
            .await;
        let _stop_res: Result<(), mpsc::SendError<()>> = stop_tx.send(());
        cancel_sender.await.expect("cancel sender joins");
        stalled_handle.join().expect("stalled server joins");
        assert_eq!(
            cancel_res,
            Err(PortError::Cancelled),
            "in-flight Ollama request must cancel cooperatively"
        );
    }

    #[tokio::test]
    async fn ollama_binary_classifier_rejects_positional_array_and_fails_open_in_router() {
        let (url, handle) = spawn_loopback_server(2, |_idx, mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            write_json_response(
                &mut stream,
                "200 OK",
                &json!({
                    "message": {
                        "content": "[\"local\",0.99,null]"
                    }
                }),
            );
        });

        let classifier = OllamaBinaryClassifier::new(OllamaRouterConfig {
            base_url: url,
            ..OllamaRouterConfig::default()
        })
        .expect("build classifier");
        let (_tx, rx) = watch::channel(false);

        let direct_res = classifier
            .classify(&RoutingInput::new("How is the cache wired?"), rx.clone())
            .await;
        assert!(
            matches!(direct_res, Err(PortError::Failed(_))),
            "positional JSON array must be rejected, got {direct_res:?}"
        );

        let router =
            ConfidenceGatedRouter::new(classifier, RouterConfig::default()).expect("build router");
        let outcome = router
            .route(&RoutingInput::new("How is the cache wired?"), rx)
            .await;
        assert_eq!(
            outcome.decision,
            RouteDecision::Frontier,
            "positional array must fail open to Frontier"
        );
        assert_eq!(
            outcome.source,
            RouteSource::FailOpenError,
            "positional array must report FailOpenError"
        );
        assert_eq!(outcome.confidence, None, "no confidence kept on error");

        handle.join().expect("mock server joins");
    }

    #[tokio::test]
    async fn ollama_binary_classifier_rejects_duplicate_fields_and_fails_open_in_router() {
        let payloads = [
            "{\"route\":\"frontier\",\"route\":\"local\",\"confidence\":0.99}",
            "{\"route\":\"local\",\"confidence\":0.2,\"confidence\":0.99}",
        ];
        let (url, handle) = spawn_loopback_server(4, move |idx, mut stream| {
            let (_line, _body) = read_http_request(&mut stream);
            let content = payloads[idx.div_euclid(2)];
            write_json_response(
                &mut stream,
                "200 OK",
                &json!({ "message": { "content": content } }),
            );
        });

        let classifier = OllamaBinaryClassifier::new(OllamaRouterConfig {
            base_url: url,
            ..OllamaRouterConfig::default()
        })
        .expect("build classifier");
        let router = ConfidenceGatedRouter::new(classifier.clone(), RouterConfig::default())
            .expect("build router");
        let (_tx, rx) = watch::channel(false);

        for case in ["duplicate route", "duplicate confidence"] {
            let direct_res = classifier
                .classify(&RoutingInput::new("How is the cache wired?"), rx.clone())
                .await;
            assert!(
                matches!(direct_res, Err(PortError::Failed(_))),
                "{case} must be rejected directly, got {direct_res:?}"
            );

            let outcome = router
                .route(&RoutingInput::new("How is the cache wired?"), rx.clone())
                .await;
            assert_eq!(
                outcome.decision,
                RouteDecision::Frontier,
                "{case} must fail open to Frontier"
            );
            assert_eq!(
                outcome.source,
                RouteSource::FailOpenError,
                "{case} must report FailOpenError"
            );
            assert_eq!(outcome.confidence, None, "{case} drops invalid confidence");
        }

        handle.join().expect("mock server joins");
    }

    fn write_sample_eval_jsonl(events_path: &Path) {
        let mut writer = SessionLogWriter::create(events_path).expect("create session log");
        writer
            .write_record(&SessionLogRecord::SessionStart {
                schema_version: 1,
                started_at_unix_ms: 1_700_000_000_000,
                ollama_model: "qwen4".to_owned(),
                tts_model: "qwen3-tts".to_owned(),
                tts_voice: "default".to_owned(),
                sample_rate_hz: 16_000,
            })
            .expect("write start");
        writer
            .write_record(&SessionLogRecord::Transition {
                previous: LoggedSessionState::Idle,
                next: LoggedSessionState::UserSpeaking,
                timestamp_ms: 10,
            })
            .expect("write transition");
        for (turn_id, outcome, user_text, assistant_text) in [
            (1, TurnOutcome::EmptyTranscript, None, None),
            (2, TurnOutcome::EmptyTranscript, Some("   "), None),
            (
                3,
                TurnOutcome::Completed,
                Some("First question"),
                Some("First answer"),
            ),
            (
                4,
                TurnOutcome::Completed,
                Some("Follow up question"),
                Some("Follow up answer"),
            ),
            (
                5,
                TurnOutcome::Completed,
                Some("Thanks!"),
                Some("You are welcome."),
            ),
        ] {
            writer
                .write_record(&SessionLogRecord::Turn {
                    report: Box::new(
                        TurnReport::from_turn(
                            TurnId::new(turn_id),
                            outcome,
                            TurnTimings::default(),
                        )
                        .with_texts(
                            user_text.map(str::to_owned),
                            assistant_text.map(str::to_owned),
                        ),
                    ),
                })
                .expect("write turn record");
        }
    }

    fn sample_eval_outcomes() -> Vec<RoutingOutcome> {
        vec![
            RoutingOutcome {
                decision: RouteDecision::Frontier,
                source: RouteSource::FailOpenLowConfidence,
                confidence: Some(0.75),
                detail: None,
            },
            RoutingOutcome {
                decision: RouteDecision::Local,
                source: RouteSource::DecisionModel,
                confidence: Some(0.95),
                detail: None,
            },
            RoutingOutcome {
                decision: RouteDecision::Local,
                source: RouteSource::FastPath,
                confidence: None,
                detail: None,
            },
        ]
    }

    #[tokio::test]
    async fn evaluate_session_jsonl_unlabeled_and_rolling_context() {
        let dir = tempdir().expect("create tempdir");
        let events_path = dir.path().join("events.jsonl");
        write_sample_eval_jsonl(&events_path);

        let router_unlabeled = RecordingRouter::new(sample_eval_outcomes());
        let unlabeled =
            evaluate_session_jsonl(&events_path, &router_unlabeled, None, Some("ws-info"))
                .await
                .expect("evaluate unlabeled");
        assert_eq!(unlabeled.evaluated_turns, 3, "only 3 real turns evaluated");
        assert_eq!(unlabeled.local_count, 2, "two local");
        assert_eq!(unlabeled.frontier_count, 1, "one frontier");
        assert_eq!(unlabeled.fast_path_count, 1, "one fast path");
        assert_eq!(unlabeled.decision_model_count, 1, "one decision model");
        assert_eq!(
            unlabeled.fail_open_low_confidence_count, 1,
            "one fail open low confidence"
        );
        assert_eq!(unlabeled.fail_open_error_count, 0, "zero fail open errors");
        assert_eq!(unlabeled.cancelled_count, 0, "zero cancelled");
        assert_eq!(unlabeled.labeled_turns, 0, "no labels");
        assert_eq!(unlabeled.accuracy, None, "accuracy is None when unlabeled");

        let inputs = router_unlabeled.inputs();
        assert_eq!(inputs.len(), 3, "three inputs recorded");
        assert!(
            inputs[0].recent_turns.is_empty(),
            "first evaluated turn has empty recent_turns"
        );
        assert_eq!(
            inputs[0].workspace_summary.as_deref(),
            Some("ws-info"),
            "workspace summary forwarded"
        );
        assert_eq!(
            inputs[1].recent_turns,
            vec![
                ChatMessage::user("First question"),
                ChatMessage::assistant("First answer"),
            ],
            "second turn receives rolling context from turn 3"
        );
        assert_eq!(
            inputs[2].recent_turns,
            vec![
                ChatMessage::user("First question"),
                ChatMessage::assistant("First answer"),
                ChatMessage::user("Follow up question"),
                ChatMessage::assistant("Follow up answer"),
            ],
            "third turn receives rolling context from turns 3 and 4"
        );
    }

    #[tokio::test]
    async fn evaluate_session_jsonl_labeled_accuracy_and_malformed() {
        let dir = tempdir().expect("create tempdir");
        let events_path = dir.path().join("events.jsonl");
        write_sample_eval_jsonl(&events_path);

        let mut labels = BTreeMap::new();
        let _prev1: Option<RouteDecision> = labels.insert(3, RouteDecision::Frontier);
        let _prev2: Option<RouteDecision> = labels.insert(4, RouteDecision::Frontier);
        let _prev3: Option<RouteDecision> = labels.insert(5, RouteDecision::Local);

        let router_labeled = RecordingRouter::new(sample_eval_outcomes());
        let labeled = evaluate_session_jsonl(&events_path, &router_labeled, Some(&labels), None)
            .await
            .expect("evaluate labeled");
        assert_eq!(labeled.labeled_turns, 3, "3 labeled turns");
        assert_eq!(labeled.correct_turns, 2, "2 correct turns");
        let acc = labeled.accuracy.expect("accuracy present");
        assert!(
            (acc - (2.0 / 3.0)).abs() < 1e-12,
            "accuracy equals 2/3, got {acc}"
        );
        assert_eq!(labeled.turns[0].matched, Some(true), "turn 3 matched");
        assert_eq!(labeled.turns[1].matched, Some(false), "turn 4 mismatched");
        assert_eq!(labeled.turns[2].matched, Some(true), "turn 5 matched");

        let bad_path = dir.path().join("bad.jsonl");
        std::fs::write(&bad_path, "{not-valid-json\n").expect("write malformed jsonl");
        let bad_res = evaluate_session_jsonl(&bad_path, &router_labeled, None, None).await;
        assert!(
            matches!(bad_res, Err(PortError::Failed(_))),
            "malformed JSONL must return PortError::Failed"
        );
    }
}
