//! Command-line argument parsing and live/replay execution for `voice-cli`.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, mpsc};

use reqwest::Url;
use reqwest::header::{HeaderName, HeaderValue};
use serde_json::Value;
use voice_core::ports::PortError;
use voice_core::{Language, ParseLanguageError};

use crate::MonotonicClock;
use crate::desktop::{
    LiveConfig, LiveObserver, RecognizerDownload, ensure_recognizer, prepare_production_ports,
    resolve_talos_store_path,
};
use crate::engine::{DEFAULT_END_OF_TURN_PAUSE_MS, EngineSummary, VoiceEngineConfig};
use crate::llm::{
    AnthropicProviderConfig, DEFAULT_OLLAMA_BASE_URL, DEFAULT_OLLAMA_MODEL, DEFAULT_SYSTEM_PROMPT,
    DEFAULT_TALOS_SESSION_ID, Effort, LlmBackend, McpServerConfig, OllamaConfig,
    ProductionLlmConfig, TalosConfig, TalosProvider, ThinkLevel, TranslationConfig,
};

const DEFAULT_CONTEXT_FILENAME: &str = "AGENTS.md";
const MAX_CONTEXT_BYTES: usize = 32_768;
const CONTEXT_TRUNCATION_NOTE: &str = "\n[context truncated at 32768 bytes]";
use crate::replay::{ReplaySummary, run_replay_file_with_ports};
use crate::speech::speech_credits;
use crate::telemetry::{TelemetryFormat, TurnReport, VecTelemetryObserver};
use crate::tts::{DEFAULT_QWEN3_1_7B_MODEL, MlxTtsConfig, resolve_tts_preset};
use crate::vocab::resolve_vocab_source;

/// Streamable HTTP MCP server endpoint parsed from a repeatable `--mcp NAME=URL` CLI flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCliServer {
    /// Caller-assigned server name (used in reports/diagnostics and duplicate checks).
    pub name: String,
    /// Streamable HTTP (`http://` or `https://`) MCP endpoint URL.
    pub url: String,
}

/// Provider selected by the voice CLI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CliLlmProvider {
    /// Ollama chat API.
    #[default]
    Ollama,
    /// Anthropic Messages API.
    Anthropic,
}

/// Active execution mode parsed from CLI arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliMode {
    /// Print CLI usage information and exit cleanly.
    Help,
    /// Print third-party speech model attributions (`speech_credits()`) and exit cleanly.
    Credits,
    /// Run a live full-duplex 1:1 spoken conversation over default host audio devices.
    Live,
    /// Run deterministic offline replay from a WAV file.
    Replay {
        /// Path to the input WAV file.
        wav_path: PathBuf,
    },
}

/// Parsed configuration for `voice-cli`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each bool is an independent command-line switch"
)]
pub struct CliArgs {
    /// Selected CLI mode.
    pub mode: CliMode,
    /// Selected LLM backend (`talos` by default, or `ollama` fallback).
    pub llm_backend: LlmBackend,
    /// Conversation provider.
    pub llm_provider: CliLlmProvider,
    /// Anthropic effort.
    pub effort: Effort,
    /// Base HTTP URL of the local Ollama server.
    pub ollama_url: String,
    /// Ollama model tag.
    pub ollama_model: String,
    /// Reasoning depth sent via Ollama's `think` parameter (Talos backend; default `off`).
    pub think: ThinkLevel,
    /// Optional explicit Ollama context window size (`options.num_ctx`, Talos backend).
    pub num_ctx: Option<u32>,
    /// Optional SQLite database path for Talos session continuity.
    pub session_db: Option<PathBuf>,
    /// Talos `SqliteRunStore` session identifier (`DEFAULT_TALOS_SESSION_ID` by default).
    pub session_id: String,
    /// Streamable HTTP MCP servers declared via repeatable `--mcp NAME=URL`.
    pub mcp_servers: Vec<McpCliServer>,
    /// Optional path to a Streamable HTTP MCP JSON configuration file (`--mcp-config`).
    pub mcp_config: Option<PathBuf>,
    /// Optional workspace root enabling read-only local tools (`read_file`, `list_files`, `search_files`; Talos only).
    pub workspace: Option<PathBuf>,
    /// Disable default cwd read-only workspace tools under Talos (`--no-workspace`; Talos only).
    pub no_workspace: bool,
    /// Optional project context file appended to the system prompt (defaults to `AGENTS.md` in the `--workspace` directory, else in the current directory, when present).
    pub context_file: Option<PathBuf>,
    /// Optional custom base system prompt replacing `DEFAULT_SYSTEM_PROMPT`.
    pub system_prompt: Option<String>,
    /// Optional TTS voice preset identifier (defaults per model when `None`).
    pub tts_voice: Option<String>,
    /// Optional TTS delivery/style instruction prompt forwarded to models that support it.
    pub tts_instruct: Option<String>,
    /// Language the person speaks (`--input-language`; English by default).
    pub input_language: Language,
    /// A second language the person may speak (`--second-input-language`; none by default).
    pub second_input_language: Option<Language>,
    /// Language the agent speaks (`--language`; English by default).
    pub output_language: Language,
    /// Translate each utterance into the output language instead of answering it (`--translate`).
    pub translate: bool,
    /// MLX TTS model identifier or resolved preset repository ID.
    pub tts_model: String,
    /// Directory where Silero VAD and speech recognizer artifacts are stored/verified.
    pub model_dir: PathBuf,
    /// Base directory where live session logs (`events.jsonl` + `mic.wav`) are created.
    pub log_dir: PathBuf,
    /// Disable persistent live session logging (`events.jsonl` and `mic.wav`).
    pub no_log: bool,
    /// Optional path to a custom vocabulary/pronunciation JSON file (`VOICE_VOCAB_FILE`).
    pub vocab_path: Option<PathBuf>,
    /// How long a pause must last before it ends a turn (`--end-of-turn-pause-ms`).
    pub end_of_turn_pause_ms: u32,
    /// Optional maximum number of concluded turns before stopping.
    pub max_turns: Option<usize>,
    /// Emit JSON lines (`true`) instead of human-readable telemetry summaries (`false`).
    pub json: bool,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            mode: CliMode::Live,
            llm_backend: LlmBackend::Talos,
            llm_provider: CliLlmProvider::Ollama,
            effort: Effort::Low,
            ollama_url: DEFAULT_OLLAMA_BASE_URL.to_owned(),
            ollama_model: DEFAULT_OLLAMA_MODEL.to_owned(),
            think: ThinkLevel::Off,
            num_ctx: None,
            session_db: None,
            session_id: DEFAULT_TALOS_SESSION_ID.to_owned(),
            mcp_servers: Vec::new(),
            mcp_config: None,
            workspace: None,
            no_workspace: false,
            context_file: None,
            system_prompt: None,
            tts_voice: None,
            tts_instruct: None,
            input_language: Language::English,
            second_input_language: None,
            output_language: Language::English,
            translate: false,
            tts_model: DEFAULT_QWEN3_1_7B_MODEL.to_owned(),
            model_dir: default_model_dir(),
            log_dir: default_log_dir(),
            no_log: false,
            vocab_path: default_vocab_path(),
            end_of_turn_pause_ms: DEFAULT_END_OF_TURN_PAUSE_MS,
            max_turns: None,
            json: false,
        }
    }
}

fn default_model_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("VOICE_MODEL_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("voice-agent-poc")
            .join("models");
    }
    PathBuf::from("models")
}

fn resolve_log_dir(voice_log_dir: Option<OsString>, home: Option<OsString>) -> PathBuf {
    if let Some(dir) = voice_log_dir
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Some(home_dir) = home
        && !home_dir.is_empty()
    {
        return PathBuf::from(home_dir)
            .join(".local")
            .join("share")
            .join("voice-agent-poc")
            .join("sessions");
    }
    PathBuf::from("sessions")
}

fn default_log_dir() -> PathBuf {
    resolve_log_dir(std::env::var_os("VOICE_LOG_DIR"), std::env::var_os("HOME"))
}

fn resolve_default_vocab_path(voice_vocab_file: Option<OsString>) -> Option<PathBuf> {
    voice_vocab_file
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

fn default_vocab_path() -> Option<PathBuf> {
    resolve_default_vocab_path(std::env::var_os("VOICE_VOCAB_FILE"))
}

/// Returns the formatted CLI help text.
#[must_use]
pub fn help_text() -> &'static str {
    "\
voice-cli — Phase 1 local real-time voice agent

USAGE:
    voice-cli [OPTIONS]

OPTIONS:
    -h, --help                   Show this help message and exit
        --credits                Show third-party speech model attributions and exit
        --replay <WAV>           Run deterministic offline replay on <WAV>
        --llm-backend <BACKEND>  LLM backend (`talos` or `ollama`; default: talos)
        --ollama-url <URL>       Ollama base HTTP URL (default: http://127.0.0.1:11434)
        --llm-provider <NAME>   ollama or anthropic (default: ollama)
        --effort <LEVEL>         Anthropic effort: low, medium, high, or max (default: low)
        --ollama-model <TAG>     Model name (required for Anthropic with ANTHROPIC_API_KEY; Ollama default: qwen4:35b-a3b-dflash2-nvfp4)
        --think <LEVEL>          Reasoning level for Talos (`off`, `low`, `medium`, `high`, `max`, or `on`; default: off)
        --num-ctx <N>            Explicit Ollama context window (`>= 1`, Talos only; default: model cap up to 32768)
        --session-db <PATH>      SQLite session DB path (Talos only; default: <session_log_dir>/talos.db in live logged mode, in-memory otherwise)
        --session-id <ID>        Talos session identifier (Talos only; default: voice-session)
        --mcp <NAME=URL>         Streamable HTTP MCP server (`http://` or `https://`, repeatable; Talos only)
        --mcp-config <PATH>      Streamable HTTP MCP JSON config file (Talos only)
        --workspace <DIR>        Workspace root for read-only tools (`read_file`, `list_files`, `search_files`; Talos only, default: current working directory; rejected with `--llm-backend ollama`)
        --no-workspace           Disable default cwd read-only workspace tools (Talos only; rejected with `--llm-backend ollama`)
        --context-file <PATH>    Project context file appended to the system prompt (default: `AGENTS.md` in the `--workspace` directory, else in the current directory, if present; `talos` and `ollama`)
        --system-prompt <TEXT>   Custom base system prompt replacing the built-in voice prompt (`talos` and `ollama`)
        --input-language <NAME>  Language you speak (English, Chinese, Japanese, Korean, German, French, Spanish, Italian, Portuguese or Russian; default: English; Chinese, Japanese and Korean use Qwen3-ASR, a 2.19 GB download)
        --second-input-language <NAME>  A second language you speak in the same session (the same ten; each turn is transcribed in the language you spoke; any two use Qwen3-ASR, a 2.19 GB download; not with `--translate`)
        --language <NAME>        Language the agent speaks (the same ten; default: English)
        --translate              Speak each utterance in the `--language` language instead of answering it (needs `--language` to differ from `--input-language`; ignores the backend, thinking, context, prompt, tool, MCP, workspace and session flags)
        --tts-voice <VOICE>      TTS voice preset (defaults per model when omitted)
        --tts-instruct <PROMPT>  Optional TTS tone/style instruction prompt (supported models only)
        --tts-model <MODEL>      Local checkpoint, Hugging Face repo ID or preset (qwen3, qwen3-1.7b, qwen3-0.6b; default: mlx-community/Qwen3-TTS-12Hz-1.7B-CustomVoice-8bit)
        --model-dir <DIR>        Speech model cache directory; missing models are downloaded here (env: VOICE_MODEL_DIR)
        --log-dir <DIR>          Live session log directory (env: VOICE_LOG_DIR)
        --no-log                 Disable persistent live session logging
        --vocab <PATH>           Custom vocabulary/pronunciation JSON (env: VOICE_VOCAB_FILE)
        --end-of-turn-pause-ms <MS>  Pause that ends your turn (>= 1; default: 288; longer also makes each reply start later)
        --max-turns <N>          Exit cleanly after <N> concluded turns (>= 1)
        --json                   Emit one JSON object per concluded turn
"
}

fn take_value<I>(flag: &str, inline: Option<&str>, iter: &mut I) -> Result<String, String>
where
    I: Iterator<Item = String>,
{
    if let Some(val) = inline {
        if val.is_empty() {
            return Err(format!("option `{flag}` requires a non-empty value"));
        }
        return Ok(val.to_owned());
    }
    iter.next()
        .filter(|val| !val.is_empty())
        .ok_or_else(|| format!("option `{flag}` requires a value"))
}

fn take_non_blank_value<I>(flag: &str, inline: Option<&str>, iter: &mut I) -> Result<String, String>
where
    I: Iterator<Item = String>,
{
    let val = take_value(flag, inline, iter)?;
    if val.trim().is_empty() {
        return Err(format!(
            "option `{flag}` requires a non-empty, non-whitespace value"
        ));
    }
    Ok(val)
}

fn is_recognized_cli_option(token: &str) -> bool {
    if matches!(
        token,
        "-h" | "--help" | "--credits" | "--json" | "--no-log" | "--no-workspace" | "--translate"
    ) {
        return true;
    }
    let name = token.split_once('=').map_or(token, |(flag, _)| flag);
    matches!(
        name,
        "--replay"
            | "--llm-provider"
            | "--effort"
            | "--llm-backend"
            | "--ollama-url"
            | "--ollama-model"
            | "--think"
            | "--num-ctx"
            | "--session-db"
            | "--session-id"
            | "--mcp"
            | "--mcp-config"
            | "--workspace"
            | "--context-file"
            | "--system-prompt"
            | "--input-language"
            | "--second-input-language"
            | "--language"
            | "--tts-voice"
            | "--tts-instruct"
            | "--tts-model"
            | "--model-dir"
            | "--log-dir"
            | "--vocab"
            | "--end-of-turn-pause-ms"
            | "--max-turns"
    )
}

fn take_non_blank_non_option_value<I>(
    flag: &str,
    inline: Option<&str>,
    iter: &mut I,
) -> Result<String, String>
where
    I: Iterator<Item = String>,
{
    let val = take_non_blank_value(flag, inline, iter)?;
    if inline.is_none() && is_recognized_cli_option(&val) {
        return Err(format!(
            "option `{flag}` requires a value (got option `{val}`; use `{flag}={val}` to pass a literal value)"
        ));
    }
    Ok(val)
}

fn take_language<I>(flag: &str, inline: Option<&str>, iter: &mut I) -> Result<Language, String>
where
    I: Iterator<Item = String>,
{
    take_non_blank_non_option_value(flag, inline, iter)?
        .parse()
        .map_err(|err: ParseLanguageError| err.to_string())
}

fn parse_llm_backend(raw: &str) -> Result<LlmBackend, String> {
    match raw {
        "talos" => Ok(LlmBackend::Talos),
        "ollama" => Ok(LlmBackend::Ollama),
        _ => Err(format!(
            "invalid `--llm-backend` value `{raw}` (expected `talos` or `ollama`)"
        )),
    }
}

fn parse_llm_provider(raw: &str) -> Result<CliLlmProvider, String> {
    match raw {
        "ollama" => Ok(CliLlmProvider::Ollama),
        "anthropic" => Ok(CliLlmProvider::Anthropic),
        _ => Err("invalid `--llm-provider` (expected ollama or anthropic)".to_owned()),
    }
}

fn parse_think_level(raw: &str) -> Result<ThinkLevel, String> {
    match raw {
        "off" => Ok(ThinkLevel::Off),
        "low" => Ok(ThinkLevel::Low),
        "medium" => Ok(ThinkLevel::Medium),
        "high" => Ok(ThinkLevel::High),
        "max" => Ok(ThinkLevel::Max),
        "on" => Ok(ThinkLevel::On),
        _ => Err(format!(
            "invalid `--think` value `{raw}` (expected `off`, `low`, `medium`, `high`, `max`, or `on`)"
        )),
    }
}

fn validate_mcp_server_name(name: &str, source: &str) -> Result<(), String> {
    if name.is_empty() || name.chars().any(char::is_whitespace) {
        return Err(format!(
            "{source} server name `{name}` must be non-empty without whitespace"
        ));
    }
    Ok(())
}

fn validate_mcp_url(url: &str, source: &str) -> Result<(), String> {
    if url.is_empty() || url.chars().any(char::is_whitespace) {
        return Err(format!(
            "{source} URL must be a non-empty `http://` or `https://` URL without whitespace"
        ));
    }
    if url.starts_with("stdio://") {
        return Err(format!(
            "{source} does not support `stdio://` transport (Streamable HTTP `http://` or `https://` only)"
        ));
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(format!(
            "{source} URL `{url}` must start with `http://` or `https://`"
        ));
    }
    let parsed =
        Url::parse(url).map_err(|err| format!("{source} URL `{url}` is not a valid URL: {err}"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none_or(str::is_empty) {
        return Err(format!("{source} URL `{url}` must include a valid host"));
    }
    Ok(())
}

fn parse_mcp_cli_server(raw: &str) -> Result<McpCliServer, String> {
    let Some((name, url)) = raw.split_once('=') else {
        return Err(format!(
            "`--mcp` expects `NAME=URL` with a non-empty name and `http://` or `https://` URL, got `{raw}`"
        ));
    };
    validate_mcp_server_name(name, "`--mcp`")?;
    validate_mcp_url(url, &format!("`--mcp` server `{name}`"))?;
    Ok(McpCliServer {
        name: name.to_owned(),
        url: url.to_owned(),
    })
}

fn reject_talos_only_flags_for_ollama(args: &CliArgs, saw_session_id: bool) -> Result<(), String> {
    if args.llm_backend != LlmBackend::Ollama {
        return Ok(());
    }
    if args.think != ThinkLevel::Off {
        return Err(
            "`--think` other than `off` is only supported with `--llm-backend talos`".to_owned(),
        );
    }
    if args.num_ctx.is_some() {
        return Err("`--num-ctx` is only supported with `--llm-backend talos`".to_owned());
    }
    if args.session_db.is_some() {
        return Err("`--session-db` is only supported with `--llm-backend talos`".to_owned());
    }
    if saw_session_id || args.session_id != DEFAULT_TALOS_SESSION_ID {
        return Err("`--session-id` is only supported with `--llm-backend talos`".to_owned());
    }
    if !args.mcp_servers.is_empty() {
        return Err("`--mcp` is only supported with `--llm-backend talos`".to_owned());
    }
    if args.mcp_config.is_some() {
        return Err("`--mcp-config` is only supported with `--llm-backend talos`".to_owned());
    }
    if args.workspace.is_some() {
        return Err("`--workspace` is only supported with `--llm-backend talos`".to_owned());
    }
    if args.no_workspace {
        return Err("`--no-workspace` is only supported with `--llm-backend talos`".to_owned());
    }
    Ok(())
}

fn parse_positive_u32(flag: &str, raw: &str) -> Result<u32, String> {
    let parsed: u32 = raw
        .parse()
        .map_err(|_| format!("invalid `{flag}` integer: `{raw}`"))?;
    if parsed == 0 {
        return Err(format!("`{flag}` must be at least 1"));
    }
    Ok(parsed)
}

fn parse_positive_usize(flag: &str, raw: &str) -> Result<usize, String> {
    let parsed: usize = raw
        .parse()
        .map_err(|_| format!("invalid `{flag}` integer: `{raw}`"))?;
    if parsed == 0 {
        return Err(format!("`{flag}` must be at least 1"));
    }
    Ok(parsed)
}

fn apply_value_flag<I>(
    flag: &str,
    inline: Option<&str>,
    iter: &mut I,
    out: &mut CliArgs,
    replay_path: &mut Option<PathBuf>,
    saw_session_id: &mut bool,
) -> Result<(), String>
where
    I: Iterator<Item = String>,
{
    match flag {
        "--replay" => {
            *replay_path = Some(PathBuf::from(take_value(flag, inline, iter)?));
        }
        "--llm-backend" => {
            let val = take_non_blank_value(flag, inline, iter)?;
            out.llm_backend = parse_llm_backend(&val)?;
        }
        "--llm-provider" => {
            out.llm_provider = parse_llm_provider(&take_non_blank_value(flag, inline, iter)?)?;
        }
        "--effort" => {
            out.effort = take_non_blank_value(flag, inline, iter)?.parse()?;
        }
        "--ollama-url" => {
            out.ollama_url = take_value(flag, inline, iter)?;
        }
        "--ollama-model" => {
            out.ollama_model = take_value(flag, inline, iter)?;
        }
        "--think" => {
            let val = take_non_blank_value(flag, inline, iter)?;
            out.think = parse_think_level(&val)?;
        }
        "--num-ctx" => {
            let val = take_non_blank_value(flag, inline, iter)?;
            out.num_ctx = Some(parse_positive_u32(flag, &val)?);
        }
        "--session-db" => {
            let val = take_non_blank_value(flag, inline, iter)?;
            out.session_db = Some(PathBuf::from(val));
        }
        "--session-id" => {
            out.session_id = take_non_blank_value(flag, inline, iter)?;
            *saw_session_id = true;
        }
        "--mcp" => {
            let val = take_non_blank_value(flag, inline, iter)?;
            out.mcp_servers.push(parse_mcp_cli_server(&val)?);
        }
        "--mcp-config" => {
            let val = take_non_blank_value(flag, inline, iter)?;
            out.mcp_config = Some(PathBuf::from(val));
        }
        "--workspace" => {
            let val = take_non_blank_value(flag, inline, iter)?;
            out.workspace = Some(PathBuf::from(val));
        }
        "--context-file" => {
            let val = take_non_blank_non_option_value(flag, inline, iter)?;
            out.context_file = Some(PathBuf::from(val));
        }
        "--system-prompt" => {
            out.system_prompt = Some(take_non_blank_non_option_value(flag, inline, iter)?);
        }
        "--input-language" => out.input_language = take_language(flag, inline, iter)?,
        "--second-input-language" => {
            out.second_input_language = Some(take_language(flag, inline, iter)?);
        }
        "--language" => out.output_language = take_language(flag, inline, iter)?,
        "--tts-voice" => {
            out.tts_voice = Some(take_value(flag, inline, iter)?);
        }
        "--tts-instruct" => {
            out.tts_instruct = Some(take_value(flag, inline, iter)?);
        }
        "--tts-model" => {
            let val = take_value(flag, inline, iter)?;
            out.tts_model =
                resolve_tts_preset(&val).map_or(val, |preset| preset.model_id.to_owned());
        }
        "--model-dir" => {
            out.model_dir = PathBuf::from(take_value(flag, inline, iter)?);
        }
        "--log-dir" => {
            out.log_dir = PathBuf::from(take_value(flag, inline, iter)?);
        }
        "--vocab" => {
            out.vocab_path = Some(PathBuf::from(take_value(flag, inline, iter)?));
        }
        "--end-of-turn-pause-ms" => {
            let val = take_non_blank_value(flag, inline, iter)?;
            out.end_of_turn_pause_ms = parse_positive_u32(flag, &val)?;
        }
        "--max-turns" => {
            let val = take_value(flag, inline, iter)?;
            out.max_turns = Some(parse_positive_usize(flag, &val)?);
        }
        other => {
            return Err(format!(
                "unknown argument `{other}` (pass --help for usage)"
            ));
        }
    }
    Ok(())
}

impl CliArgs {
    /// Parses CLI arguments (excluding `argv[0]`).
    ///
    /// # Errors
    ///
    /// Returns a human-readable diagnostic message on unknown flags, missing/invalid values,
    /// conflicting `--credits`/`--replay` or `--workspace`/`--no-workspace` flags, malformed
    /// `--mcp` entries, an unknown `--input-language`, `--second-input-language` or `--language`,
    /// `--second-input-language` with `--translate` or naming the `--input-language` language,
    /// `--translate` with `--language` and `--input-language` naming the same language,
    /// or Talos-only flags combined with `--llm-backend ollama`. The workspace and Talos-only
    /// checks are skipped with `--translate`, which ignores those flags.
    pub fn parse<I, S>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let mut out = Self::default();
        let mut saw_credits = false;
        let mut saw_session_id = false;
        let mut saw_model = false;
        let mut saw_effort = false;
        let mut replay_path: Option<PathBuf> = None;
        let mut iter = args
            .into_iter()
            .map(|item| item.into().to_string_lossy().into_owned());

        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "-h" | "--help" => {
                    out.mode = CliMode::Help;
                    return Ok(out);
                }
                "--credits" => saw_credits = true,
                "--json" => out.json = true,
                "--no-log" => out.no_log = true,
                "--no-workspace" => out.no_workspace = true,
                "--translate" => out.translate = true,
                _ => {
                    let (flag, inline) = match arg.split_once('=') {
                        Some((k, v)) => (k, Some(v)),
                        None => (arg.as_str(), None),
                    };
                    saw_model |= flag == "--ollama-model";
                    saw_effort |= flag == "--effort";
                    apply_value_flag(
                        flag,
                        inline,
                        &mut iter,
                        &mut out,
                        &mut replay_path,
                        &mut saw_session_id,
                    )?;
                }
            }
        }

        if out.llm_backend == LlmBackend::Ollama
            && (out.llm_provider == CliLlmProvider::Anthropic || saw_effort)
        {
            return Err("Anthropic provider and effort require `--llm-backend talos`".to_owned());
        }
        if out.llm_provider == CliLlmProvider::Anthropic {
            if !saw_model || out.ollama_model.trim().is_empty() {
                return Err("Anthropic requires an explicit `--ollama-model`".to_owned());
            }
            if out.think != ThinkLevel::Off {
                return Err("Anthropic uses `--effort`; set `--think` to off".to_owned());
            }
        } else if saw_effort {
            return Err("`--effort` requires `--llm-provider anthropic`".to_owned());
        }
        if saw_credits && replay_path.is_some() {
            return Err("`--credits` and `--replay` cannot be combined".to_owned());
        }
        if let Some(second) = out.second_input_language {
            if out.translate {
                return Err(
                    "`--second-input-language` and `--translate` cannot be combined: translation \
                     needs one input language"
                        .to_owned(),
                );
            }
            if second == out.input_language {
                return Err(
                    "`--second-input-language` and `--input-language` need different languages"
                        .to_owned(),
                );
            }
        }
        if out.translate {
            // Translation ignores the backend, workspace and tool flags, so they cannot conflict.
            if out.output_language == out.input_language {
                return Err(
                    "`--translate` needs `--language` and `--input-language` set to different \
                     languages"
                        .to_owned(),
                );
            }
        } else {
            if out.workspace.is_some() && out.no_workspace {
                return Err("`--workspace` and `--no-workspace` cannot be combined".to_owned());
            }
            reject_talos_only_flags_for_ollama(&out, saw_session_id)?;
        }
        out.mode = if saw_credits {
            CliMode::Credits
        } else if let Some(wav_path) = replay_path {
            CliMode::Replay { wav_path }
        } else {
            CliMode::Live
        };

        Ok(out)
    }

    /// Returns the selected [`TelemetryFormat`] (`JsonLines` if `--json`, else `Human`).
    #[must_use]
    pub const fn telemetry_format(&self) -> TelemetryFormat {
        if self.json {
            TelemetryFormat::JsonLines
        } else {
            TelemetryFormat::Human
        }
    }
}

/// Backend execution seam allowing in-memory CLI tests without real hardware or servers.
pub trait CliBackend {
    /// Executes live 1:1 mode, writing turn telemetry to `stdout` and diagnostics to `stderr`.
    ///
    /// # Errors
    ///
    /// Returns [`PortError`] if creating session logs, loading models, warming Ollama/TTS,
    /// opening audio, or running fails.
    fn run_live(
        &mut self,
        args: &CliArgs,
        stdout: &mut dyn Write,
        stderr: &mut dyn Write,
    ) -> Result<EngineSummary, PortError>;

    /// Executes offline `--replay <wav>` mode, writing turn telemetry to `stdout`.
    ///
    /// # Errors
    ///
    /// Returns [`PortError`] if decoding the WAV, loading models/workers, or running replay fails.
    fn run_replay(
        &mut self,
        args: &CliArgs,
        wav_path: &Path,
        stdout: &mut dyn Write,
    ) -> Result<ReplaySummary, PortError>;
}

/// Production [`CliBackend`] wiring real Silero VAD, local ASR, Talos/Ollama LLM, MLX TTS, and `cpal` audio.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProductionCliBackend;

fn validate_bearer_token(token: &str, label: &str) -> Result<String, PortError> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Err(PortError::Failed(format!(
            "MCP {label} must not be empty or whitespace-only"
        )));
    }
    let header_str = format!("Bearer {trimmed}");
    if HeaderValue::from_str(&header_str).is_err() {
        return Err(PortError::Failed(format!(
            "MCP {label} contains invalid HTTP header characters"
        )));
    }
    Ok(trimmed.to_owned())
}

fn require_mcp_string_field(
    path: &Path,
    subject: &str,
    obj: &serde_json::Map<String, Value>,
    field: &str,
) -> Result<String, PortError> {
    match obj.get(field) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(PortError::Failed(format!(
            "MCP config `{}` {subject} field `{field}` must be a string",
            path.display()
        ))),
        None => Err(PortError::Failed(format!(
            "MCP config `{}` {subject} is missing required field `{field}`",
            path.display()
        ))),
    }
}

fn resolve_mcp_entry_bearer_token<F>(
    path: &Path,
    name: &str,
    obj: &serde_json::Map<String, Value>,
    env_lookup: &F,
) -> Result<Option<String>, PortError>
where
    F: Fn(&str) -> Option<String>,
{
    let inline_token = match obj.get("bearer_token") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => Some(validate_bearer_token(
            raw,
            &format!("config `{}` server `{name}` `bearer_token`", path.display()),
        )?),
        Some(_) => {
            return Err(PortError::Failed(format!(
                "MCP config `{}` server `{name}` field `bearer_token` must be a string",
                path.display()
            )));
        }
    };

    let token_env_name = match obj.get("bearer_token_env") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            if raw.is_empty() || raw.chars().any(char::is_whitespace) {
                return Err(PortError::Failed(format!(
                    "MCP config `{}` server `{name}` field `bearer_token_env` must be a non-empty env var name without whitespace",
                    path.display()
                )));
            }
            Some(raw.clone())
        }
        Some(_) => {
            return Err(PortError::Failed(format!(
                "MCP config `{}` server `{name}` field `bearer_token_env` must be a string",
                path.display()
            )));
        }
    };

    if inline_token.is_some() && token_env_name.is_some() {
        return Err(PortError::Failed(format!(
            "MCP config `{}` server `{name}` cannot specify both `bearer_token` and `bearer_token_env`",
            path.display()
        )));
    }

    if let Some(env_name) = token_env_name {
        let raw_env = env_lookup(&env_name).ok_or_else(|| {
            PortError::Failed(format!(
                "MCP config `{}` server `{name}` requires env var `{env_name}`, which is unset",
                path.display()
            ))
        })?;
        Ok(Some(validate_bearer_token(
            &raw_env,
            &format!(
                "config `{}` server `{name}` env var `{env_name}`",
                path.display()
            ),
        )?))
    } else {
        Ok(inline_token)
    }
}

fn parse_mcp_entry_headers(
    path: &Path,
    name: &str,
    obj: &serde_json::Map<String, Value>,
) -> Result<Vec<(String, String)>, PortError> {
    let header_map = match obj.get("headers") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Object(map)) => map,
        Some(_) => {
            return Err(PortError::Failed(format!(
                "MCP config `{}` server `{name}` field `headers` must be a JSON object",
                path.display()
            )));
        }
    };

    let mut headers = Vec::with_capacity(header_map.len());
    for (header_name, header_val) in header_map {
        if header_name.eq_ignore_ascii_case("authorization") {
            return Err(PortError::Failed(format!(
                "MCP config `{}` server `{name}` header `{header_name}` is forbidden; use `bearer_token` or `bearer_token_env`",
                path.display()
            )));
        }
        if header_name.is_empty() || HeaderName::from_bytes(header_name.as_bytes()).is_err() {
            return Err(PortError::Failed(format!(
                "MCP config `{}` server `{name}` contains invalid HTTP header name `{header_name}`",
                path.display()
            )));
        }
        let Value::String(val_str) = header_val else {
            return Err(PortError::Failed(format!(
                "MCP config `{}` server `{name}` header `{header_name}` must have a string value",
                path.display()
            )));
        };
        if HeaderValue::from_str(val_str).is_err() {
            return Err(PortError::Failed(format!(
                "MCP config `{}` server `{name}` header `{header_name}` contains invalid HTTP header value characters",
                path.display()
            )));
        }
        headers.push((header_name.clone(), val_str.clone()));
    }
    Ok(headers)
}

fn parse_mcp_entry_object<F>(
    path: &Path,
    idx: usize,
    entry: &Value,
    env_lookup: &F,
) -> Result<McpServerConfig, PortError>
where
    F: Fn(&str) -> Option<String>,
{
    let Some(obj) = entry.as_object() else {
        return Err(PortError::Failed(format!(
            "MCP config `{}` entry #{idx} must be a JSON object",
            path.display()
        )));
    };

    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "name" | "url" | "bearer_token" | "bearer_token_env" | "headers"
        ) {
            return Err(PortError::Failed(format!(
                "MCP config `{}` entry #{idx} contains unknown field `{key}`",
                path.display()
            )));
        }
    }

    let name = require_mcp_string_field(path, &format!("entry #{idx}"), obj, "name")?;
    validate_mcp_server_name(
        &name,
        &format!("MCP config `{}` entry #{idx}", path.display()),
    )
    .map_err(PortError::Failed)?;

    let url = require_mcp_string_field(path, &format!("server `{name}`"), obj, "url")?;
    validate_mcp_url(
        &url,
        &format!("MCP config `{}` server `{name}`", path.display()),
    )
    .map_err(PortError::Failed)?;

    let bearer_token = resolve_mcp_entry_bearer_token(path, &name, obj, env_lookup)?;
    let headers = parse_mcp_entry_headers(path, &name, obj)?;

    Ok(McpServerConfig {
        name,
        url,
        bearer_token,
        headers,
    })
}

fn load_mcp_config_file_with_env<F>(
    path: &Path,
    env_lookup: &F,
) -> Result<Vec<McpServerConfig>, PortError>
where
    F: Fn(&str) -> Option<String>,
{
    let raw = std::fs::read_to_string(path).map_err(|err| {
        PortError::Failed(format!(
            "failed to read MCP config `{}`: {err}",
            path.display()
        ))
    })?;
    let parsed: Value = serde_json::from_str(&raw).map_err(|err| {
        PortError::Failed(format!(
            "failed to parse MCP config `{}` JSON at line {} column {}",
            path.display(),
            err.line(),
            err.column()
        ))
    })?;

    let entries = match parsed {
        Value::Array(items) => items,
        Value::Object(mut map) => {
            for key in map.keys() {
                if key != "servers" {
                    return Err(PortError::Failed(format!(
                        "MCP config `{}` contains unknown top-level field `{key}`",
                        path.display()
                    )));
                }
            }
            let Some(servers_val) = map.remove("servers") else {
                return Err(PortError::Failed(format!(
                    "MCP config `{}` object must contain a `servers` array",
                    path.display()
                )));
            };
            let Value::Array(items) = servers_val else {
                return Err(PortError::Failed(format!(
                    "MCP config `{}` field `servers` must be a JSON array",
                    path.display()
                )));
            };
            items
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            return Err(PortError::Failed(format!(
                "MCP config `{}` must be a JSON array or a `{{\"servers\":[...]}}` object",
                path.display()
            )));
        }
    };

    let mut out = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        out.push(parse_mcp_entry_object(path, idx, entry, env_lookup)?);
    }
    Ok(out)
}

fn resolve_mcp_servers_with_env<F>(
    mcp_config: Option<&Path>,
    cli_servers: &[McpCliServer],
    env_lookup: F,
) -> Result<Vec<McpServerConfig>, PortError>
where
    F: Fn(&str) -> Option<String>,
{
    let mut merged = match mcp_config {
        Some(path) => load_mcp_config_file_with_env(path, &env_lookup)?,
        None => Vec::new(),
    };

    for cli_server in cli_servers {
        validate_mcp_server_name(&cli_server.name, "`--mcp`").map_err(PortError::Failed)?;
        validate_mcp_url(
            &cli_server.url,
            &format!("`--mcp` server `{}`", cli_server.name),
        )
        .map_err(PortError::Failed)?;
        merged.push(McpServerConfig {
            name: cli_server.name.clone(),
            url: cli_server.url.clone(),
            bearer_token: None,
            headers: Vec::new(),
        });
    }

    let mut seen = HashSet::with_capacity(merged.len());
    for server in &merged {
        if !seen.insert(server.name.as_str()) {
            return Err(PortError::Failed(format!(
                "duplicate MCP server name `{}` across `--mcp-config` and `--mcp`",
                server.name
            )));
        }
    }

    Ok(merged)
}

fn resolve_talos_workspace_root(
    workspace: Option<&Path>,
    no_workspace: bool,
) -> Result<Option<PathBuf>, PortError> {
    if workspace.is_some() && no_workspace {
        return Err(PortError::Failed(
            "`--workspace` and `--no-workspace` cannot be combined".to_owned(),
        ));
    }
    if no_workspace {
        return Ok(None);
    }
    let root = match workspace {
        Some(dir) => dir.to_path_buf(),
        None => std::env::current_dir().map_err(|err| {
            PortError::Failed(format!(
                "failed to resolve current working directory for Talos workspace: {err}"
            ))
        })?,
    };
    drop(
        harness::workspace::Workspace::new(&root, None).map_err(|err| {
            PortError::Failed(format!(
                "invalid `--workspace` directory `{}`: {err}",
                root.display()
            ))
        })?,
    );
    Ok(Some(root))
}

struct LoadedContext {
    label: String,
    text: String,
}

fn truncate_context_text(raw: &str) -> String {
    if raw.len() <= MAX_CONTEXT_BYTES {
        return raw.to_owned();
    }
    let boundary = raw.floor_char_boundary(MAX_CONTEXT_BYTES);
    let prefix = raw.get(..boundary).unwrap_or("");
    let mut out = String::with_capacity(boundary.saturating_add(CONTEXT_TRUNCATION_NOTE.len()));
    out.push_str(prefix);
    out.push_str(CONTEXT_TRUNCATION_NOTE);
    out
}

fn resolve_base_system_prompt(system_prompt: Option<&str>) -> Result<&str, PortError> {
    match system_prompt {
        Some(prompt) => {
            if prompt.trim().is_empty() {
                return Err(PortError::Failed(
                    "`--system-prompt` must not be empty or whitespace-only".to_owned(),
                ));
            }
            Ok(prompt)
        }
        None => Ok(DEFAULT_SYSTEM_PROMPT),
    }
}

fn load_context_text(
    context_file: Option<&Path>,
    cwd: &Path,
    default_dir: &Path,
) -> Result<Option<LoadedContext>, PortError> {
    let (label, path, required) = match context_file {
        Some(configured) => {
            if configured.as_os_str().is_empty()
                || configured.to_str().is_some_and(|s| s.trim().is_empty())
            {
                return Err(PortError::Failed(
                    "`--context-file` path must not be empty or whitespace-only".to_owned(),
                ));
            }
            let resolved = if configured.is_absolute() {
                configured.to_path_buf()
            } else {
                cwd.join(configured)
            };
            (configured.display().to_string(), resolved, true)
        }
        None => (
            DEFAULT_CONTEXT_FILENAME.to_owned(),
            default_dir.join(DEFAULT_CONTEXT_FILENAME),
            false,
        ),
    };

    let raw = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if !required && err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            let subject = if required {
                "`--context-file`"
            } else {
                "default context file"
            };
            return Err(PortError::Failed(format!(
                "failed to read {subject} `{}`: {err}",
                path.display()
            )));
        }
    };

    if raw.trim().is_empty() {
        return Ok(None);
    }

    Ok(Some(LoadedContext {
        label,
        text: truncate_context_text(&raw),
    }))
}

fn resolve_system_prompt(
    system_prompt: Option<&str>,
    context_file: Option<&Path>,
    cwd: &Path,
    default_dir: &Path,
) -> Result<String, PortError> {
    let base = resolve_base_system_prompt(system_prompt)?;
    match load_context_text(context_file, cwd, default_dir)? {
        Some(ctx) => Ok(format!(
            "{base}\n\nProject context ({}):\n{}",
            ctx.label, ctx.text
        )),
        None => Ok(base.to_owned()),
    }
}

/// Builds the Talos or Ollama config, reading the context file, MCP config and workspace.
fn build_reply_llm_config<F>(
    args: &CliArgs,
    cwd: &Path,
    asr_vocabulary: &[String],
    provider_override: Option<TalosProvider>,
    env_lookup: F,
) -> Result<ProductionLlmConfig, PortError>
where
    F: Fn(&str) -> Option<String>,
{
    // Default context dir: the effective workspace root (`--workspace`, joined onto the
    // injected cwd when relative), else the cwd. `--no-workspace` keeps the cwd.
    let default_context_dir = match (args.workspace.as_deref(), args.no_workspace) {
        // A non-directory workspace is rejected later with the dedicated
        // "invalid `--workspace` directory" error; don't mask it with a context-read error.
        (Some(ws), false) if cwd.join(ws).is_dir() => cwd.join(ws),
        _ => cwd.to_path_buf(),
    };
    let system_prompt = resolve_system_prompt(
        args.system_prompt.as_deref(),
        args.context_file.as_deref(),
        cwd,
        &default_context_dir,
    )?;

    let llm = match args.llm_backend {
        LlmBackend::Talos => {
            let provider = match (provider_override, args.llm_provider) {
                (Some(provider), _) => provider,
                (None, CliLlmProvider::Ollama) => TalosProvider::Ollama,
                (None, CliLlmProvider::Anthropic) => {
                    let api_key = env_lookup("ANTHROPIC_API_KEY")
                        .filter(|key| !key.trim().is_empty())
                        .ok_or_else(|| {
                            PortError::Failed(
                                "ANTHROPIC_API_KEY must be set for the Anthropic provider"
                                    .to_owned(),
                            )
                        })?;
                    TalosProvider::Anthropic(AnthropicProviderConfig {
                        model: args.ollama_model.clone(),
                        effort: args.effort,
                        api_key,
                    })
                }
            };
            let mcp_servers = resolve_mcp_servers_with_env(
                args.mcp_config.as_deref(),
                &args.mcp_servers,
                env_lookup,
            )?;
            let workspace_root =
                resolve_talos_workspace_root(args.workspace.as_deref(), args.no_workspace)?;
            let num_ctx = match &provider {
                TalosProvider::Ollama => args.num_ctx,
                TalosProvider::Anthropic(_) => None,
            };
            let talos = TalosConfig {
                provider,
                base_url: args.ollama_url.clone(),
                model: args.ollama_model.clone(),
                system_prompt,
                vocabulary: asr_vocabulary.to_vec(),
                think: args.think,
                num_ctx,
                session_id: args.session_id.clone(),
                store_path: resolve_talos_store_path(args.session_db.as_deref(), None),
                mcp_servers,
                workspace_root,
                ..TalosConfig::default()
            };
            talos.validate()?;
            ProductionLlmConfig::Talos(Box::new(talos))
        }
        LlmBackend::Ollama => {
            reject_talos_only_flags_for_ollama(args, false).map_err(PortError::Failed)?;
            let ollama = OllamaConfig {
                base_url: args.ollama_url.clone(),
                model: args.ollama_model.clone(),
                system_prompt,
                vocabulary: asr_vocabulary.to_vec(),
                ..OllamaConfig::default()
            };
            ollama.validate()?;
            ProductionLlmConfig::Ollama(ollama)
        }
    };
    Ok(llm)
}

fn build_live_config_with_env_and_lookup<F>(
    args: &CliArgs,
    cwd: &Path,
    env_vocab_file: Option<&OsStr>,
    home: Option<&OsStr>,
    provider_override: Option<TalosProvider>,
    env_lookup: F,
) -> Result<LiveConfig, PortError>
where
    F: Fn(&str) -> Option<String>,
{
    let vocab = resolve_vocab_source(args.vocab_path.as_deref(), env_vocab_file, home).load()?;
    let asr_vocabulary = vocab.normalized_vocabulary();
    let engine = VoiceEngineConfig {
        max_turns: args.max_turns,
        pronunciation_lexicon: vocab.pronunciation_lexicon(),
        ..VoiceEngineConfig::default()
    }
    .with_end_of_turn_pause_ms(args.end_of_turn_pause_ms);
    engine.validate()?;

    let llm = if args.translate {
        ProductionLlmConfig::Translation(TranslationConfig {
            base_url: args.ollama_url.clone(),
            model: args.ollama_model.clone(),
            ..TranslationConfig::default()
        })
    } else {
        build_reply_llm_config(args, cwd, &asr_vocabulary, provider_override, env_lookup)?
    };

    let mut tts = MlxTtsConfig::for_model(&args.tts_model, args.tts_voice.as_deref());
    tts.instruct.clone_from(&args.tts_instruct);
    tts.validate()?;

    let config = LiveConfig {
        engine,
        llm,
        tts,
        input_language: args.input_language,
        second_input_language: args.second_input_language,
        output_language: args.output_language,
        enforce_reply_language: true,
        asr_vocabulary,
        model_dir: args.model_dir.clone(),
        aligner_model_dir: None,
        session_log_dir: (!args.no_log).then(|| args.log_dir.clone()),
    };
    config.validate()?;
    Ok(config)
}

#[cfg(test)]
fn build_live_config_with_cwd_and_env(
    args: &CliArgs,
    cwd: &Path,
    env_vocab_file: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<LiveConfig, PortError> {
    build_live_config_with_env_and_lookup(args, cwd, env_vocab_file, home, None, |_| None)
}

#[cfg(test)]
fn build_live_config_with_env(
    args: &CliArgs,
    env_vocab_file: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<LiveConfig, PortError> {
    let cwd = std::env::current_dir().map_err(|err| {
        PortError::Failed(format!(
            "failed to resolve current working directory: {err}"
        ))
    })?;
    build_live_config_with_env_and_lookup(args, &cwd, env_vocab_file, home, None, |_| None)
}

fn build_live_config_in_cwd(args: &CliArgs, cwd: &Path) -> Result<LiveConfig, PortError> {
    build_live_config_with_provider_in_cwd(args, cwd, None)
}

fn build_live_config_with_provider_in_cwd(
    args: &CliArgs,
    cwd: &Path,
    provider: Option<TalosProvider>,
) -> Result<LiveConfig, PortError> {
    let env_vocab_file = std::env::var_os("VOICE_VOCAB_FILE");
    let home = std::env::var_os("HOME");
    build_live_config_with_env_and_lookup(
        args,
        cwd,
        env_vocab_file.as_deref(),
        home.as_deref(),
        provider,
        |key| std::env::var(key).ok(),
    )
}

/// Resolves parsed CLI arguments into the [`LiveConfig`] that [`crate::start_live`] takes.
///
/// This is where flags, environment variables (`VOICE_VOCAB_FILE`, `HOME`, MCP bearer token
/// variables), the current directory and the context, vocabulary and MCP config files are read.
///
/// # Errors
///
/// Returns [`PortError`] if the current directory cannot be resolved, a context, vocabulary or MCP
/// config file cannot be loaded, or a resolved config is invalid.
pub fn build_live_config(args: &CliArgs) -> Result<LiveConfig, PortError> {
    let cwd = std::env::current_dir().map_err(|err| {
        PortError::Failed(format!(
            "failed to resolve current working directory: {err}"
        ))
    })?;
    build_live_config_in_cwd(args, &cwd)
}

/// Builds the live configuration with an app-supplied Talos provider for conversation.
///
/// Translation keeps its Ollama configuration. The provider credential comes from the caller.
///
/// # Errors
/// Returns the same configuration and file errors as [`build_live_config`].
pub fn build_live_config_with_provider(
    args: &CliArgs,
    provider: TalosProvider,
) -> Result<LiveConfig, PortError> {
    let cwd = std::env::current_dir().map_err(|err| {
        PortError::Failed(format!(
            "failed to resolve current working directory: {err}"
        ))
    })?;
    build_live_config_with_provider_in_cwd(args, &cwd, Some(provider))
}

fn write_report_line(
    stdout: &mut dyn Write,
    report: &TurnReport,
    format: TelemetryFormat,
) -> Result<(), PortError> {
    let line = report.format_with(format)?;
    writeln!(stdout, "{line}")
        .and_then(|()| stdout.flush())
        .map_err(|err| PortError::Failed(format!("failed to write telemetry output: {err}")))
}

#[cfg(test)]
fn open_live_session_log(
    args: &CliArgs,
    config: &LiveConfig,
    stderr: &mut dyn Write,
) -> Result<crate::session_log::SessionLog, PortError> {
    crate::desktop::open_live_session_log(&args.log_dir, config, Some(stderr))
}

struct CliLiveObserver {
    tx: Mutex<mpsc::Sender<TurnReport>>,
}

impl LiveObserver for CliLiveObserver {
    fn on_turn_report(&self, report: &TurnReport) {
        if let Ok(tx) = self.tx.lock() {
            drop(tx.send(report.clone()));
        }
    }
}

impl ProductionCliBackend {
    fn run_live_with_configs(
        args: &CliArgs,
        config: LiveConfig,
        stdout: &mut dyn Write,
        stderr: &mut dyn Write,
    ) -> Result<EngineSummary, PortError> {
        let (report_tx, report_rx) = mpsc::channel::<TurnReport>();
        let observer = Arc::new(CliLiveObserver {
            tx: Mutex::new(report_tx),
        });
        let session = crate::desktop::start_live_with_configs(
            config,
            observer,
            Some(stderr),
            RecognizerDownload::Any,
        )?;

        let format = args.telemetry_format();
        while let Ok(report) = report_rx.recv() {
            write_report_line(stdout, &report, format)?;
        }

        session.join()
    }

    fn run_replay_with_configs(
        args: &CliArgs,
        config: LiveConfig,
        wav_path: &Path,
        stdout: &mut dyn Write,
    ) -> Result<ReplaySummary, PortError> {
        let asr_path = ensure_recognizer(
            &config.model_dir,
            config.input_language,
            config.second_input_language,
        )?;
        let ports = prepare_production_ports(
            &config.model_dir,
            &asr_path,
            config.llm,
            config.tts,
            (config.input_language, config.second_input_language),
            config.output_language,
            config.enforce_reply_language,
            &config.asr_vocabulary,
            config.aligner_model_dir,
        )?;

        let summary = run_replay_file_with_ports(
            wav_path,
            config.engine,
            ports,
            MonotonicClock::new(),
            VecTelemetryObserver::new(),
        )?;

        let format = args.telemetry_format();
        for report in &summary.turns {
            write_report_line(stdout, report, format)?;
        }

        Ok(summary)
    }

    #[cfg(test)]
    fn run_live_in_cwd(
        args: &CliArgs,
        cwd: &Path,
        stdout: &mut dyn Write,
        stderr: &mut dyn Write,
    ) -> Result<EngineSummary, PortError> {
        let configs = build_live_config_in_cwd(args, cwd)?;
        Self::run_live_with_configs(args, configs, stdout, stderr)
    }

    #[cfg(test)]
    fn run_replay_in_cwd(
        args: &CliArgs,
        cwd: &Path,
        wav_path: &Path,
        stdout: &mut dyn Write,
    ) -> Result<ReplaySummary, PortError> {
        let configs = build_live_config_in_cwd(args, cwd)?;
        Self::run_replay_with_configs(args, configs, wav_path, stdout)
    }
}

impl CliBackend for ProductionCliBackend {
    fn run_live(
        &mut self,
        args: &CliArgs,
        stdout: &mut dyn Write,
        stderr: &mut dyn Write,
    ) -> Result<EngineSummary, PortError> {
        let configs = build_live_config(args)?;
        Self::run_live_with_configs(args, configs, stdout, stderr)
    }

    fn run_replay(
        &mut self,
        args: &CliArgs,
        wav_path: &Path,
        stdout: &mut dyn Write,
    ) -> Result<ReplaySummary, PortError> {
        let configs = build_live_config(args)?;
        Self::run_replay_with_configs(args, configs, wav_path, stdout)
    }
}

/// Runs the CLI pipeline using an explicit [`CliBackend`] and custom `stdout`/`stderr` sinks.
pub fn run_cli_with_backend<I, S, B>(
    args: I,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    backend: &mut B,
) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
    B: CliBackend,
{
    let parsed = match CliArgs::parse(args) {
        Ok(parsed) => parsed,
        Err(msg) => {
            drop(writeln!(stderr, "error: {msg}"));
            return ExitCode::FAILURE;
        }
    };

    match &parsed.mode {
        CliMode::Help => {
            if write!(stdout, "{}", help_text()).is_err() || stdout.flush().is_err() {
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        CliMode::Credits => {
            if writeln!(stdout, "{}", speech_credits()).is_err() || stdout.flush().is_err() {
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        CliMode::Live => match backend.run_live(&parsed, stdout, stderr) {
            Ok(_) => ExitCode::SUCCESS,
            Err(err) => {
                drop(writeln!(stderr, "error: {err}"));
                ExitCode::FAILURE
            }
        },
        CliMode::Replay { wav_path } => match backend.run_replay(&parsed, wav_path, stdout) {
            Ok(_) => ExitCode::SUCCESS,
            Err(err) => {
                drop(writeln!(stderr, "error: {err}"));
                ExitCode::FAILURE
            }
        },
    }
}

/// Runs the CLI pipeline against the production backend using `stdout`/`stderr` sinks.
pub fn run_cli<I, S>(args: I, stdout: &mut dyn Write, stderr: &mut dyn Write) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut backend = ProductionCliBackend;
    run_cli_with_backend(args, stdout, stderr, &mut backend)
}

/// Entry point helper invoked by `voice-cli`'s `main()`, reading `std::env::args_os().skip(1)`.
#[must_use]
pub fn run_from_env() -> ExitCode {
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    run_cli(std::env::args_os().skip(1), &mut stdout, &mut stderr)
}

#[cfg(test)]
mod tests {
    #[test]
    fn anthropic_primary_cli_requires_model_key_and_compatible_flags() {
        for args in [
            &["--llm-provider=anthropic"][..],
            &["--effort=low"],
            &[
                "--llm-provider=anthropic",
                "--ollama-model=m",
                "--think=low",
            ],
            &[
                "--llm-provider=anthropic",
                "--ollama-model=m",
                "--llm-backend=ollama",
            ],
            &["--llm-backend=ollama", "--effort=high"],
            &["--llm-provider=bad"],
            &[
                "--llm-provider=anthropic",
                "--ollama-model=m",
                "--effort=bad",
            ],
            &["--anthropic-api-key=fixture"],
        ] {
            assert!(CliArgs::parse(args.iter().copied()).is_err(), "{args:?}");
        }

        let mut args = CliArgs::parse([
            "--llm-provider=anthropic",
            "--ollama-model= custom-claude ",
            "--effort=high",
            "--no-workspace",
        ])
        .expect("parse Anthropic flags");
        args.num_ctx = Some(0);
        let cwd = tempfile::tempdir().expect("temporary context directory");
        for missing in [None, Some("  ".to_owned())] {
            let error = build_reply_llm_config(&args, cwd.path(), &[], None, |_| missing.clone())
                .expect_err("missing Anthropic API key");
            assert!(
                matches!(error, PortError::Failed(message) if message.contains("ANTHROPIC_API_KEY"))
            );
        }
        let config = build_reply_llm_config(&args, cwd.path(), &[], None, |name| {
            assert_eq!(name, "ANTHROPIC_API_KEY");
            Some("fixture-api-key".to_owned())
        })
        .expect("build Anthropic config");
        let ProductionLlmConfig::Talos(config) = config else {
            panic!("expected Talos config");
        };
        let TalosProvider::Anthropic(provider) = &config.provider else {
            panic!("expected Anthropic provider");
        };
        assert_eq!(provider.model, " custom-claude ");
        assert_eq!(provider.effort, Effort::High);
        assert_eq!(provider.api_key, "fixture-api-key");
        assert_eq!(config.num_ctx, None);
        assert!(!format!("{config:?}").contains("fixture-api-key"));

        let defaults = CliArgs::parse(std::iter::empty::<&str>()).expect("default CLI");
        assert_eq!(defaults.llm_provider, CliLlmProvider::Ollama);
        assert_eq!(defaults.effort, Effort::Low);
    }

    use std::fs;

    use tempfile::tempdir;
    use voice_core::TurnId;
    use voice_core::{SessionState, TurnOutcome, TurnTimings};

    use super::*;
    use crate::llm::{ProductionLlmClient, write_llm_startup_diagnostics};
    use voice_core::ports::{CancelCheck, LlmClient};
    use voice_core::{ChatMessage, ResponderEvent};

    #[derive(Default)]
    struct FakeCliBackend {
        live_calls: Vec<CliArgs>,
        replay_calls: Vec<(CliArgs, PathBuf)>,
        fail_with: Option<PortError>,
        enable_session_log: bool,
    }

    fn fake_report() -> TurnReport {
        TurnReport::from_turn(
            TurnId::new(1),
            TurnOutcome::Completed,
            TurnTimings {
                speech_start_ms: Some(10),
                vad_end_ms: Some(100),
                stt_done_ms: Some(180),
                llm_ttft_ms: Some(280),
                first_clause_ms: Some(310),
                tts_ttfa_ms: Some(390),
                dac_first_sample_ms: Some(420),
                barge_in_cutoff_ms: None,
            },
        )
    }

    impl CliBackend for FakeCliBackend {
        fn run_live(
            &mut self,
            args: &CliArgs,
            stdout: &mut dyn Write,
            stderr: &mut dyn Write,
        ) -> Result<EngineSummary, PortError> {
            self.live_calls.push(args.clone());
            if let Some(ref err) = self.fail_with {
                return Err(err.clone());
            }
            if self.enable_session_log && !args.no_log {
                let configs = build_live_config(args)?;
                let _log = open_live_session_log(args, &configs, stderr)?;
            }
            let report = fake_report();
            write_report_line(stdout, &report, args.telemetry_format())?;
            Ok(EngineSummary {
                reports: vec![report],
                final_state: SessionState::Idle,
                completed_turns: 1,
                interrupted_turns: 0,
                failed_turns: 0,
                empty_transcript_turns: 0,
            })
        }

        fn run_replay(
            &mut self,
            args: &CliArgs,
            wav_path: &Path,
            stdout: &mut dyn Write,
        ) -> Result<ReplaySummary, PortError> {
            self.replay_calls
                .push((args.clone(), wav_path.to_path_buf()));
            if let Some(ref err) = self.fail_with {
                return Err(err.clone());
            }
            let report = fake_report();
            write_report_line(stdout, &report, args.telemetry_format())?;
            Ok(ReplaySummary {
                input_duration_ms: 1_000,
                source_sample_rate_hz: 16_000,
                source_channels: 1,
                turns: vec![report],
                playback_samples_written: 480,
                final_state: SessionState::Idle,
            })
        }
    }

    #[test]
    fn help_and_credits_modes_write_expected_output_to_stdout() {
        let mut backend = FakeCliBackend::default();

        let mut out_help = Vec::new();
        let mut err_help = Vec::new();
        let code_help =
            run_cli_with_backend(["--help"], &mut out_help, &mut err_help, &mut backend);
        assert_eq!(code_help, ExitCode::SUCCESS, "--help returns SUCCESS");
        assert!(err_help.is_empty(), "--help writes nothing to stderr");
        let help_str = String::from_utf8(out_help).expect("utf-8 help");
        assert!(
            help_str.contains("--replay") && help_str.contains("--credits"),
            "help mentions --replay and --credits"
        );

        let mut out_credits = Vec::new();
        let mut err_credits = Vec::new();
        let code_credits = run_cli_with_backend(
            ["--credits"],
            &mut out_credits,
            &mut err_credits,
            &mut backend,
        );
        assert_eq!(code_credits, ExitCode::SUCCESS, "--credits returns SUCCESS");
        assert!(err_credits.is_empty(), "--credits writes nothing to stderr");
        let credits_str = String::from_utf8(out_credits).expect("utf-8 credits");
        assert!(
            credits_str.contains("Parakeet TDT 0.6B v3") && credits_str.contains("Silero VAD v6.3"),
            "--credits outputs speech_credits()"
        );
        assert!(
            backend.live_calls.is_empty() && backend.replay_calls.is_empty(),
            "help and credits do not invoke engine backend"
        );
    }

    #[test]
    fn parses_all_configuration_flags_and_drives_replay_and_live_modes() {
        let mut backend = FakeCliBackend::default();
        let mut out = Vec::new();
        let mut err = Vec::new();

        let code = run_cli_with_backend(
            [
                "--replay",
                "sample.wav",
                "--ollama-url=http://127.0.0.1:11435",
                "--ollama-model",
                "qwen-test",
                "--tts-voice",
                "af_sky",
                "--tts-model",
                "custom-test",
                "--model-dir",
                "/tmp/models",
                "--max-turns",
                "3",
                "--json",
            ],
            &mut out,
            &mut err,
            &mut backend,
        );
        assert_eq!(code, ExitCode::SUCCESS, "replay returns SUCCESS");
        assert!(err.is_empty(), "no stderr on successful replay");
        assert_eq!(backend.replay_calls.len(), 1, "one replay call recorded");
        let (parsed, wav) = &backend.replay_calls[0];
        assert_eq!(wav, &PathBuf::from("sample.wav"), "replay wav path");
        assert_eq!(parsed.ollama_url, "http://127.0.0.1:11435", "ollama url");
        assert_eq!(parsed.ollama_model, "qwen-test", "ollama model");
        assert_eq!(parsed.tts_voice.as_deref(), Some("af_sky"), "tts voice");
        assert_eq!(parsed.tts_model, "custom-test", "tts model");
        assert_eq!(parsed.model_dir, PathBuf::from("/tmp/models"), "model dir");
        assert_eq!(parsed.max_turns, Some(3), "max turns");
        assert!(parsed.json, "json flag set");

        let json_line = String::from_utf8(out).expect("utf-8 json output");
        let parsed_report: TurnReport =
            serde_json::from_str(json_line.trim()).expect("valid JSON line emitted");
        assert_eq!(
            parsed_report.mouth_to_ear_ms,
            Some(320),
            "JSON line carries mouth_to_ear_ms"
        );

        // Live mode defaults (human format).
        let mut live_out = Vec::new();
        let mut live_err = Vec::new();
        let live_code = run_cli_with_backend(
            ["--max-turns", "1"],
            &mut live_out,
            &mut live_err,
            &mut backend,
        );
        assert_eq!(live_code, ExitCode::SUCCESS, "live returns SUCCESS");
        assert_eq!(backend.live_calls.len(), 1, "one live call recorded");
        let human = String::from_utf8(live_out).expect("utf-8 human output");
        assert!(
            human.contains("mouth_to_ear=320ms"),
            "human output includes mouth_to_ear latency"
        );
    }

    #[test]
    fn invalid_arguments_and_backend_errors_return_failure_with_stderr() {
        let mut backend = FakeCliBackend::default();

        for bad_args in [
            vec!["--unknown-flag"],
            vec!["--replay"],
            vec!["--max-turns", "0"],
            vec!["--max-turns", "abc"],
            vec!["--credits", "--replay", "foo.wav"],
        ] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_cli_with_backend(bad_args, &mut out, &mut err, &mut backend);
            assert_eq!(code, ExitCode::FAILURE, "bad args return FAILURE");
            assert!(out.is_empty(), "bad args write nothing to stdout");
            assert!(
                !err.is_empty(),
                "bad args write diagnostic message to stderr"
            );
        }

        backend.fail_with = Some(PortError::Unavailable("no audio device".to_owned()));
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_cli_with_backend(["--max-turns", "1"], &mut out, &mut err, &mut backend);
        assert_eq!(code, ExitCode::FAILURE, "backend error returns FAILURE");
        let err_str = String::from_utf8(err).expect("utf-8 error");
        assert!(
            err_str.contains("no audio device"),
            "stderr preserves backend diagnostic"
        );
    }

    #[test]
    fn resolve_log_dir_precedence_without_mutating_env() {
        assert_eq!(
            resolve_log_dir(
                Some(OsString::from("/custom/sessions")),
                Some(OsString::from("/home/alice")),
            ),
            PathBuf::from("/custom/sessions"),
            "VOICE_LOG_DIR takes highest precedence"
        );
        assert_eq!(
            resolve_log_dir(Some(OsString::new()), Some(OsString::from("/home/alice"))),
            PathBuf::from("/home/alice/.local/share/voice-agent-poc/sessions"),
            "empty VOICE_LOG_DIR falls back to HOME"
        );
        assert_eq!(
            resolve_log_dir(None, Some(OsString::from("/home/alice"))),
            PathBuf::from("/home/alice/.local/share/voice-agent-poc/sessions"),
            "unset VOICE_LOG_DIR uses HOME/.local/share/voice-agent-poc/sessions"
        );
        assert_eq!(
            resolve_log_dir(None, Some(OsString::new())),
            PathBuf::from("sessions"),
            "empty HOME falls back to relative sessions"
        );
        assert_eq!(
            resolve_log_dir(None, None),
            PathBuf::from("sessions"),
            "unset VOICE_LOG_DIR and HOME fall back to relative sessions"
        );
    }

    #[test]
    fn parses_log_dir_and_no_log_flags_and_rejects_empty_values() {
        let parsed_space = CliArgs::parse(["--log-dir", "/tmp/voice-logs", "--no-log"])
            .expect("parse space-separated --log-dir and --no-log");
        assert_eq!(
            parsed_space.log_dir,
            PathBuf::from("/tmp/voice-logs"),
            "space-separated --log-dir parsed"
        );
        assert!(parsed_space.no_log, "--no-log sets no_log true");

        let parsed_eq = CliArgs::parse(["--log-dir=/tmp/voice-logs-eq"]).expect("parse --log-dir=");
        assert_eq!(
            parsed_eq.log_dir,
            PathBuf::from("/tmp/voice-logs-eq"),
            "--log-dir= parsed"
        );
        assert!(!parsed_eq.no_log, "no_log defaults to false");

        for bad in [vec!["--log-dir"], vec!["--log-dir="], vec!["--log-dir", ""]] {
            assert!(
                CliArgs::parse(bad).is_err(),
                "empty or missing --log-dir must be rejected"
            );
        }

        let help = help_text();
        assert!(
            help.contains("--log-dir") && help.contains("--no-log"),
            "help_text documents --log-dir and --no-log"
        );
    }

    #[test]
    fn live_mode_logs_session_path_to_stderr_preserving_json_stdout_and_non_live_modes_create_nothing()
     {
        let dir = tempdir().expect("create tempdir");
        let log_dir_str = dir.path().to_str().expect("utf-8 tempdir").to_owned();
        let mut backend = FakeCliBackend {
            enable_session_log: true,
            ..FakeCliBackend::default()
        };

        // Live mode with --json writes `session_log=<path>` to stderr and pure TurnReport JSONL to stdout.
        let mut live_out = Vec::new();
        let mut live_err = Vec::new();
        let live_code = run_cli_with_backend(
            ["--log-dir", &log_dir_str, "--json"],
            &mut live_out,
            &mut live_err,
            &mut backend,
        );
        assert_eq!(live_code, ExitCode::SUCCESS, "live mode succeeds");
        let err_str = String::from_utf8(live_err).expect("utf-8 stderr");
        let session_path = err_str
            .lines()
            .find_map(|line| line.strip_prefix("session_log="))
            .expect("stderr includes session_log=<path>");
        let session_dir = PathBuf::from(session_path);
        assert!(
            session_dir.starts_with(dir.path()),
            "session directory created under --log-dir"
        );
        assert!(
            session_dir.join("events.jsonl").is_file() && session_dir.join("mic.wav").is_file(),
            "events.jsonl and mic.wav initialized"
        );

        let stdout_str = String::from_utf8(live_out).expect("utf-8 stdout");
        assert!(
            !stdout_str.contains("session_log="),
            "stdout must not contain session_log="
        );
        let parsed_report: TurnReport =
            serde_json::from_str(stdout_str.trim()).expect("stdout remains valid TurnReport JSON");
        assert_eq!(
            parsed_report.turn_id, 1,
            "TurnReport JSON round-trips cleanly"
        );

        // Non-logging modes (--no-log, --replay, --help, --credits) must create nothing in a fresh log dir.
        let empty_dir = tempdir().expect("create fresh empty tempdir");
        let empty_str = empty_dir.path().to_str().expect("utf-8 tempdir").to_owned();

        for args in [
            vec!["--log-dir", &empty_str, "--no-log"],
            vec!["--log-dir", &empty_str, "--replay", "sample.wav"],
            vec!["--log-dir", &empty_str, "--help"],
            vec!["--log-dir", &empty_str, "--credits"],
        ] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_cli_with_backend(args, &mut out, &mut err, &mut backend);
            assert_eq!(code, ExitCode::SUCCESS, "mode exits cleanly");
            let err_text = String::from_utf8(err).expect("utf-8 stderr");
            assert!(
                !err_text.contains("session_log="),
                "non-logging mode must not emit session_log= to stderr"
            );
            let entry_count = fs::read_dir(empty_dir.path())
                .expect("read empty log dir")
                .count();
            assert_eq!(
                entry_count, 0,
                "non-logging mode must create zero session directories"
            );
        }
    }

    #[test]
    fn production_run_live_fails_closed_when_log_dir_is_regular_file() {
        let dir = tempdir().expect("create tempdir");
        let file_path = dir.path().join("not_a_directory");
        fs::write(&file_path, b"occupied").expect("write regular file");
        let file_str = file_path.to_str().expect("utf-8 path");

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run_cli(["--log-dir", file_str], &mut stdout, &mut stderr);
        assert_eq!(
            code,
            ExitCode::FAILURE,
            "regular file --log-dir must fail closed before model loading"
        );
        assert!(stdout.is_empty(), "failure writes nothing to stdout");
        let err_str = String::from_utf8(stderr).expect("utf-8 stderr");
        assert!(
            !err_str.contains("session_log="),
            "failure must not emit session_log="
        );
        assert!(
            err_str.contains("error:") && err_str.contains("failed to prepare"),
            "stderr reports descriptive PortError: {err_str}"
        );
    }

    #[test]
    fn parses_vocab_flag_and_documents_in_help_text() {
        let parsed_space =
            CliArgs::parse(["--vocab", "/tmp/custom-vocab.json"]).expect("parse --vocab <PATH>");
        assert_eq!(
            parsed_space.vocab_path,
            Some(PathBuf::from("/tmp/custom-vocab.json")),
            "space-separated --vocab parsed"
        );

        let parsed_eq =
            CliArgs::parse(["--vocab=/tmp/eq-vocab.json"]).expect("parse --vocab=<PATH>");
        assert_eq!(
            parsed_eq.vocab_path,
            Some(PathBuf::from("/tmp/eq-vocab.json")),
            "equals-separated --vocab= parsed"
        );

        for bad in [vec!["--vocab"], vec!["--vocab="], vec!["--vocab", ""]] {
            assert!(
                CliArgs::parse(bad).is_err(),
                "empty or missing --vocab must be rejected"
            );
        }

        let help = help_text();
        assert!(
            help.contains("--vocab") && help.contains("VOICE_VOCAB_FILE"),
            "help_text documents --vocab and VOICE_VOCAB_FILE"
        );
    }

    fn setup_vocab_fixture(root: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let cli_path = root.join("cli-vocab.json");
        let env_path = root.join("env-vocab.json");
        let home_dir = root.join("home");
        let default_vocab = home_dir
            .join(".local")
            .join("share")
            .join("voice-agent-poc")
            .join("vocab.json");
        fs::create_dir_all(default_vocab.parent().expect("parent exists"))
            .expect("create data dir");

        fs::write(
            &cli_path,
            r#"{"vocabulary":["  CliTerm  ","cliterm"],"pronunciations":{"CliTerm":"See Ell Eye"}}"#,
        )
        .expect("write cli vocab");
        fs::write(
            &env_path,
            r#"{"vocabulary":["EnvTerm"],"pronunciations":{"EnvTerm":"En Vee"}}"#,
        )
        .expect("write env vocab");
        fs::write(
            &default_vocab,
            r#"{"vocabulary":["DefaultTerm"],"pronunciations":{"DefaultTerm":"Dee Fault"}}"#,
        )
        .expect("write default vocab");
        (cli_path, env_path, home_dir, default_vocab)
    }

    #[test]
    fn build_live_config_with_env_enforces_precedence_and_wires_all_ports() {
        let dir = tempdir().expect("create tempdir");
        let (cli_path, env_path, home_dir, _default_vocab) = setup_vocab_fixture(dir.path());

        let cli_args = CliArgs {
            vocab_path: Some(cli_path),
            ..CliArgs::default()
        };
        let cli_cfg = build_live_config_with_env(
            &cli_args,
            Some(env_path.as_os_str()),
            Some(home_dir.as_os_str()),
        )
        .expect("cli vocab builds configs");
        assert_eq!(
            cli_cfg.asr_vocabulary,
            vec!["CliTerm".to_owned()],
            "ASR vocabulary wired from --vocab"
        );
        let ProductionLlmConfig::Talos(talos_cfg) = &cli_cfg.llm else {
            panic!("default llm_backend builds ProductionLlmConfig::Talos");
        };
        assert_eq!(
            talos_cfg.vocabulary,
            vec!["CliTerm".to_owned()],
            "TalosConfig vocabulary wired from --vocab"
        );
        assert!(
            talos_cfg
                .effective_system_prompt()
                .contains("Known domain terms: CliTerm"),
            "Talos effective_system_prompt includes CliTerm"
        );
        assert_eq!(
            cli_cfg.engine.pronunciation_lexicon.rewrite("CliTerm."),
            "See Ell Eye.",
            "VoiceEngineConfig pronunciation_lexicon wired from --vocab"
        );

        let ollama_cli_args = CliArgs {
            llm_backend: LlmBackend::Ollama,
            vocab_path: Some(cli_args.vocab_path.expect("cli vocab path")),
            ..CliArgs::default()
        };
        let ollama_cfg = build_live_config_with_env(
            &ollama_cli_args,
            Some(env_path.as_os_str()),
            Some(home_dir.as_os_str()),
        )
        .expect("ollama cli vocab builds configs");
        let ProductionLlmConfig::Ollama(ollama_inner) = &ollama_cfg.llm else {
            panic!("--llm-backend ollama builds ProductionLlmConfig::Ollama");
        };
        assert_eq!(
            ollama_inner.vocabulary,
            vec!["CliTerm".to_owned()],
            "OllamaConfig vocabulary wired from --vocab"
        );
        assert!(
            ollama_inner
                .effective_system_prompt()
                .contains("Known domain terms: CliTerm"),
            "Ollama effective_system_prompt includes CliTerm"
        );

        let no_cli_args = CliArgs {
            vocab_path: None,
            ..CliArgs::default()
        };
        let env_cfg = build_live_config_with_env(
            &no_cli_args,
            Some(env_path.as_os_str()),
            Some(home_dir.as_os_str()),
        )
        .expect("env vocab builds configs");
        assert_eq!(
            env_cfg.asr_vocabulary,
            vec!["EnvTerm".to_owned()],
            "VOICE_VOCAB_FILE overrides HOME default"
        );
        assert_eq!(
            env_cfg.engine.pronunciation_lexicon.rewrite("EnvTerm!"),
            "En Vee!",
            "VOICE_VOCAB_FILE wires pronunciation lexicon"
        );
    }

    #[test]
    fn build_live_config_with_env_handles_optional_default_and_fallbacks() {
        let dir = tempdir().expect("create tempdir");
        let (_cli_path, _env_path, home_dir, default_vocab) = setup_vocab_fixture(dir.path());
        let no_cli_args = CliArgs {
            vocab_path: None,
            ..CliArgs::default()
        };

        let default_cfg = build_live_config_with_env(
            &no_cli_args,
            Some(OsStr::new("")),
            Some(home_dir.as_os_str()),
        )
        .expect("empty env falls back to default vocab.json");
        assert_eq!(
            default_cfg.asr_vocabulary,
            vec!["DefaultTerm".to_owned()],
            "empty VOICE_VOCAB_FILE falls back to HOME default"
        );
        assert_eq!(
            default_cfg
                .engine
                .pronunciation_lexicon
                .rewrite("DefaultTerm"),
            "Dee Fault",
            "HOME default wires pronunciation lexicon"
        );

        let fresh_home = dir.path().join("fresh-home");
        let missing_default_cfg =
            build_live_config_with_env(&no_cli_args, None, Some(fresh_home.as_os_str()))
                .expect("missing optional default succeeds");
        let ProductionLlmConfig::Talos(missing_talos) = &missing_default_cfg.llm else {
            panic!("default llm_backend builds TalosConfig");
        };
        assert!(
            missing_default_cfg.asr_vocabulary.is_empty()
                && missing_talos.vocabulary.is_empty()
                && missing_default_cfg.engine.pronunciation_lexicon.is_empty(),
            "missing optional default produces empty vocab and lexicon"
        );

        fs::write(&default_vocab, "{bad json").expect("corrupt default vocab");
        let Err(bad_default_err) =
            build_live_config_with_env(&no_cli_args, None, Some(home_dir.as_os_str()))
        else {
            panic!("malformed optional default must fail closed");
        };
        assert!(
            matches!(bad_default_err, PortError::Failed(_)),
            "malformed optional default returns PortError::Failed: {bad_default_err:?}"
        );

        assert_eq!(
            resolve_default_vocab_path(Some(OsString::new())),
            None,
            "empty VOICE_VOCAB_FILE produces None"
        );
        assert_eq!(
            resolve_default_vocab_path(Some(OsString::from("/tmp/v.json"))),
            Some(PathBuf::from("/tmp/v.json")),
            "non-empty VOICE_VOCAB_FILE produces Some"
        );
    }

    #[test]
    fn production_live_and_replay_fail_closed_on_missing_or_malformed_explicit_vocab() {
        let dir = tempdir().expect("create tempdir");
        let log_dir = dir.path().join("logs");
        fs::create_dir_all(&log_dir).expect("create log dir");
        let log_dir_str = log_dir.to_str().expect("utf-8 log dir").to_owned();

        let missing_vocab = dir.path().join("missing-vocab.json");
        let missing_vocab_str = missing_vocab.to_str().expect("utf-8 path").to_owned();

        let malformed_vocab = dir.path().join("malformed-vocab.json");
        fs::write(&malformed_vocab, r#"{"unknownField":1}"#).expect("write malformed vocab");
        let malformed_vocab_str = malformed_vocab.to_str().expect("utf-8 path").to_owned();

        let wav_path = dir.path().join("dummy.wav");
        let wav_str = wav_path.to_str().expect("utf-8 wav path").to_owned();

        for args in [
            vec!["--log-dir", &log_dir_str, "--vocab", &missing_vocab_str],
            vec!["--log-dir", &log_dir_str, "--vocab", &malformed_vocab_str],
            vec!["--replay", &wav_str, "--vocab", &missing_vocab_str],
            vec!["--replay", &wav_str, "--vocab", &malformed_vocab_str],
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let code = run_cli(args, &mut stdout, &mut stderr);
            assert_eq!(
                code,
                ExitCode::FAILURE,
                "invalid explicit --vocab must fail closed before model loading"
            );
            assert!(stdout.is_empty(), "failure writes nothing to stdout");
            let err_str = String::from_utf8(stderr).expect("utf-8 stderr");
            assert!(
                err_str.contains("error:") && err_str.contains("vocabulary"),
                "stderr describes vocabulary failure: {err_str}"
            );
            assert!(
                !err_str.contains("session_log="),
                "failure must occur before creating session log"
            );
        }

        let created_logs = fs::read_dir(&log_dir).expect("read log dir").count();
        assert_eq!(
            created_logs, 0,
            "fail-closed --vocab error must not create any session log directories"
        );
    }

    fn build_tts_cfg(args: &CliArgs) -> MlxTtsConfig {
        build_live_config(args)
            .expect("build production configs")
            .tts
    }

    #[test]
    fn cli_default_tts_preset_and_help_text_use_qwen3_only() {
        let default_args = CliArgs::default();
        assert_eq!(
            default_args.tts_model,
            crate::tts::DEFAULT_QWEN3_1_7B_MODEL,
            "CliArgs::default() sets tts_model to DEFAULT_QWEN3_1_7B_MODEL"
        );
        assert_eq!(
            default_args.tts_voice, None,
            "CliArgs::default() keeps tts_voice None"
        );
        assert_eq!(
            default_args.tts_instruct, None,
            "CliArgs::default() keeps tts_instruct None"
        );

        let default_tts_cfg = build_tts_cfg(&default_args);
        assert_eq!(
            default_tts_cfg.model,
            crate::tts::DEFAULT_QWEN3_1_7B_MODEL,
            "default CliArgs builds Qwen3 1.7B MlxTtsConfig"
        );
        assert_eq!(
            default_tts_cfg.voice.as_deref(),
            Some(crate::tts::DEFAULT_QWEN3_VOICE),
            "default CliArgs supplies DEFAULT_QWEN3_VOICE"
        );
        assert_eq!(
            default_tts_cfg.instruct, None,
            "default CliArgs keeps MlxTtsConfig::instruct None"
        );

        let help = help_text();
        assert!(
            help.contains("default: mlx-community/Qwen3-TTS-12Hz-1.7B-CustomVoice-8bit"),
            "help_text documents Qwen3 1.7B as the --tts-model default"
        );
        for alias in ["qwen3", "qwen3-1.7b", "qwen3-0.6b"] {
            assert!(
                help.contains(alias),
                "help_text must document --tts-model alias `{alias}`"
            );
        }
        for removed in ["kokoro", "chatterbox", "soprano", "low-resource"] {
            assert!(
                !help.contains(removed),
                "help_text must not mention removed TTS preset `{removed}`"
            );
        }
    }

    #[test]
    fn tts_model_alias_resolution_voice_defaults_session_metadata_and_help_text() {
        let cases = [
            ("kokoro", "kokoro", None),
            (
                "Qwen3",
                crate::tts::DEFAULT_QWEN3_1_7B_MODEL,
                Some(crate::tts::DEFAULT_QWEN3_VOICE),
            ),
            (
                "qwen3-1.7b",
                crate::tts::DEFAULT_QWEN3_1_7B_MODEL,
                Some(crate::tts::DEFAULT_QWEN3_VOICE),
            ),
            (
                "qwen3-0.6b",
                crate::tts::DEFAULT_QWEN3_0_6B_MODEL,
                Some(crate::tts::DEFAULT_QWEN3_VOICE),
            ),
            ("custom-org/custom-tts", "custom-org/custom-tts", None),
        ];

        for (raw_model, expected_model, expected_voice) in cases {
            let args = CliArgs::parse(["--tts-model", raw_model]).expect("parse --tts-model");
            assert_eq!(
                args.tts_model, expected_model,
                "resolved model for {raw_model}"
            );
            assert_eq!(args.tts_voice, None, "omitted --tts-voice stays None");

            let tts_cfg = build_tts_cfg(&args);
            assert_eq!(tts_cfg.model, expected_model, "tts_cfg.model");
            assert_eq!(
                tts_cfg.voice.as_deref(),
                expected_voice,
                "tts_cfg.voice for {raw_model}"
            );
        }

        // Explicit --tts-voice overrides preset default or supplies voice for unknown model.
        let qwen_override = CliArgs::parse(["--tts-model", "qwen3", "--tts-voice", "serena"])
            .expect("parse qwen3 with voice override");
        let qwen_cfg = build_tts_cfg(&qwen_override);
        assert_eq!(
            qwen_cfg.voice.as_deref(),
            Some("serena"),
            "explicit --tts-voice overrides preset default"
        );

        let custom_override =
            CliArgs::parse(["--tts-model", "custom-org/x", "--tts-voice", "alice"])
                .expect("parse custom model with voice");
        let custom_cfg = build_tts_cfg(&custom_override);
        assert_eq!(
            custom_cfg.model, "custom-org/x",
            "custom model kept verbatim"
        );
        assert_eq!(
            custom_cfg.voice.as_deref(),
            Some("alice"),
            "custom model takes explicit voice"
        );
    }

    #[test]
    fn live_session_metadata_records_resolved_preset_model_and_voice() {
        let dir = tempdir().expect("create tempdir");
        let log_dir_str = dir.path().to_str().expect("utf-8 tempdir");
        let mut backend = FakeCliBackend {
            enable_session_log: true,
            ..FakeCliBackend::default()
        };
        let cases: &[(&[&str], &str, &str)] = &[
            (
                &["--log-dir", log_dir_str],
                crate::tts::DEFAULT_QWEN3_1_7B_MODEL,
                crate::tts::DEFAULT_QWEN3_VOICE,
            ),
            (
                &["--log-dir", log_dir_str, "--tts-model", "qwen3-0.6b"],
                crate::tts::DEFAULT_QWEN3_0_6B_MODEL,
                crate::tts::DEFAULT_QWEN3_VOICE,
            ),
            (
                &[
                    "--log-dir",
                    log_dir_str,
                    "--tts-model",
                    "custom-org/custom-tts",
                ],
                "custom-org/custom-tts",
                "",
            ),
        ];
        for &(argv, expected_model, expected_meta_voice) in cases {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_cli_with_backend(argv.iter().copied(), &mut out, &mut err, &mut backend);
            assert_eq!(code, ExitCode::SUCCESS, "live run succeeds for {argv:?}");
            let err_str = String::from_utf8(err).expect("utf-8 stderr");
            let session_path = err_str
                .lines()
                .find_map(|line| line.strip_prefix("session_log="))
                .expect("stderr has session_log=");
            let events_text = fs::read_to_string(PathBuf::from(session_path).join("events.jsonl"))
                .expect("read events.jsonl");
            let first_line: serde_json::Value =
                serde_json::from_str(events_text.lines().next().expect("session_start line"))
                    .expect("parse session_start JSON");
            assert_eq!(
                first_line["tts_model"], expected_model,
                "session_start tts_model matches resolved preset for {argv:?}"
            );
            assert_eq!(
                first_line["tts_voice"], expected_meta_voice,
                "session_start tts_voice matches resolved default for {argv:?}"
            );
        }
    }

    #[test]
    fn parses_tts_instruct_flag_and_documents_in_help_text() {
        assert_eq!(
            CliArgs::default().tts_instruct,
            None,
            "CliArgs::default() keeps tts_instruct None"
        );

        let parsed_space = CliArgs::parse(["--tts-instruct", "Speak warmly and calmly."])
            .expect("parse --tts-instruct <PROMPT>");
        assert_eq!(
            parsed_space.tts_instruct.as_deref(),
            Some("Speak warmly and calmly."),
            "space-separated --tts-instruct parsed"
        );

        let parsed_eq = CliArgs::parse(["--tts-instruct=Energetic and crisp."])
            .expect("parse --tts-instruct=<PROMPT>");
        assert_eq!(
            parsed_eq.tts_instruct.as_deref(),
            Some("Energetic and crisp."),
            "equals-separated --tts-instruct= parsed"
        );

        for bad in [
            vec!["--tts-instruct"],
            vec!["--tts-instruct="],
            vec!["--tts-instruct", ""],
        ] {
            assert!(
                CliArgs::parse(bad).is_err(),
                "missing or empty --tts-instruct must be rejected"
            );
        }

        let help = help_text();
        assert!(
            help.contains("--tts-instruct <PROMPT>"),
            "help_text documents --tts-instruct <PROMPT>"
        );
    }

    #[test]
    fn build_live_config_and_cli_wire_and_validate_tts_instruct() {
        let dir = tempdir().expect("create tempdir");
        let fresh_home = dir.path().join("fresh-home");
        let vocab_file = dir.path().join("empty-vocab.json");
        fs::write(&vocab_file, "{}").expect("write empty vocab json");

        let parsed_space = CliArgs::parse(["--tts-instruct", "Speak warmly and calmly."])
            .expect("parse --tts-instruct <PROMPT>");
        let wired_cfg =
            build_live_config_with_env(&parsed_space, None, Some(fresh_home.as_os_str()))
                .expect("valid tts_instruct wires MlxTtsConfig");
        assert_eq!(
            wired_cfg.tts.instruct.as_deref(),
            Some("Speak warmly and calmly."),
            "build_live_config_with_env forwards tts_instruct into MlxTtsConfig::instruct"
        );

        let unset_cfg =
            build_live_config_with_env(&CliArgs::default(), None, Some(fresh_home.as_os_str()))
                .expect("unset tts_instruct keeps MlxTtsConfig::instruct None");
        assert_eq!(
            unset_cfg.tts.instruct, None,
            "unset tts_instruct leaves MlxTtsConfig::instruct None"
        );

        let blank_args = CliArgs {
            tts_instruct: Some("   \t ".to_owned()),
            ..CliArgs::default()
        };
        let Err(blank_err) =
            build_live_config_with_env(&blank_args, None, Some(fresh_home.as_os_str()))
        else {
            panic!("whitespace-only tts_instruct must fail closed");
        };
        assert!(
            matches!(blank_err, PortError::Failed(_)),
            "whitespace-only tts_instruct returns PortError::Failed: {blank_err:?}"
        );

        // End-to-end CLI fails closed before creating session logs or loading models.
        let log_dir = dir.path().join("logs");
        fs::create_dir_all(&log_dir).expect("create log dir");
        let log_dir_str = log_dir.to_str().expect("utf-8 log dir").to_owned();
        let vocab_str = vocab_file.to_str().expect("utf-8 vocab path").to_owned();
        let wav_path = dir.path().join("dummy.wav");
        let wav_str = wav_path.to_str().expect("utf-8 wav path").to_owned();

        for args in [
            vec![
                "--log-dir",
                &log_dir_str,
                "--vocab",
                &vocab_str,
                "--tts-instruct",
                "   ",
            ],
            vec![
                "--replay",
                &wav_str,
                "--vocab",
                &vocab_str,
                "--tts-instruct",
                " \t ",
            ],
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let code = run_cli(args, &mut stdout, &mut stderr);
            assert_eq!(
                code,
                ExitCode::FAILURE,
                "whitespace-only --tts-instruct fails closed"
            );
            assert!(stdout.is_empty(), "failure writes nothing to stdout");
            let err_str = String::from_utf8(stderr).expect("utf-8 stderr");
            assert!(
                err_str.contains("error:") && err_str.contains("instruct"),
                "stderr describes instruct failure: {err_str}"
            );
            assert!(
                !err_str.contains("session_log="),
                "failure must occur before creating session log"
            );
        }

        let created_logs = fs::read_dir(&log_dir).expect("read log dir").count();
        assert_eq!(
            created_logs, 0,
            "fail-closed --tts-instruct error must not create any session log directories"
        );
    }

    #[test]
    fn parses_talos_backend_thinking_num_ctx_session_and_mcp_flags() {
        let defaults = CliArgs::default();
        assert_eq!(defaults.llm_backend, LlmBackend::Talos, "default backend");
        assert_eq!(defaults.think, ThinkLevel::Off, "default think level");
        assert_eq!(defaults.num_ctx, None, "default num_ctx");
        assert_eq!(defaults.session_db, None, "default session_db");
        assert_eq!(
            defaults.session_id, DEFAULT_TALOS_SESSION_ID,
            "default session_id"
        );
        assert!(defaults.mcp_servers.is_empty(), "default mcp_servers empty");
        assert_eq!(defaults.mcp_config, None, "default mcp_config");

        let parsed_space = CliArgs::parse([
            "--llm-backend",
            "talos",
            "--think",
            "medium",
            "--num-ctx",
            "16384",
            "--session-db",
            "/tmp/voice-session.db",
            "--session-id",
            "kitchen-assistant",
            "--mcp",
            "home=http://127.0.0.1:9001/mcp",
            "--mcp",
            "notes=https://notes.local/mcp?token=ok=1",
            "--mcp-config",
            "/tmp/mcp-servers.json",
        ])
        .expect("parse space-separated Talos and MCP flags");
        assert_eq!(parsed_space.llm_backend, LlmBackend::Talos, "talos backend");
        assert_eq!(parsed_space.think, ThinkLevel::Medium, "medium think");
        assert_eq!(parsed_space.num_ctx, Some(16_384), "num_ctx");
        assert_eq!(
            parsed_space.session_db,
            Some(PathBuf::from("/tmp/voice-session.db")),
            "session_db"
        );
        assert_eq!(parsed_space.session_id, "kitchen-assistant", "session_id");
        assert_eq!(
            parsed_space.mcp_servers,
            vec![
                McpCliServer {
                    name: "home".to_owned(),
                    url: "http://127.0.0.1:9001/mcp".to_owned(),
                },
                McpCliServer {
                    name: "notes".to_owned(),
                    url: "https://notes.local/mcp?token=ok=1".to_owned(),
                },
            ],
            "repeatable --mcp preserves order and splits on first '='"
        );
        assert_eq!(
            parsed_space.mcp_config,
            Some(PathBuf::from("/tmp/mcp-servers.json")),
            "mcp_config"
        );
    }

    #[test]
    fn parses_equals_syntax_and_all_think_levels_and_ollama_off() {
        let parsed_eq = CliArgs::parse([
            "--llm-backend=talos",
            "--think=high",
            "--num-ctx=8192",
            "--session-db=/tmp/eq.db",
            "--session-id=eq-sess",
            "--mcp=calendar=https://cal.local/mcp",
            "--mcp-config=/tmp/eq-mcp.json",
        ])
        .expect("parse '=' syntax for all new flags");
        assert_eq!(parsed_eq.think, ThinkLevel::High, "equals --think");
        assert_eq!(parsed_eq.num_ctx, Some(8192), "equals --num-ctx");
        assert_eq!(
            parsed_eq.session_db,
            Some(PathBuf::from("/tmp/eq.db")),
            "equals --session-db"
        );
        assert_eq!(parsed_eq.session_id, "eq-sess", "equals --session-id");
        assert_eq!(parsed_eq.mcp_servers.len(), 1, "equals --mcp count");
        assert_eq!(
            parsed_eq.mcp_config,
            Some(PathBuf::from("/tmp/eq-mcp.json")),
            "equals --mcp-config"
        );

        for (raw, expected) in [
            ("off", ThinkLevel::Off),
            ("low", ThinkLevel::Low),
            ("medium", ThinkLevel::Medium),
            ("high", ThinkLevel::High),
            ("max", ThinkLevel::Max),
            ("on", ThinkLevel::On),
        ] {
            let parsed = CliArgs::parse(["--think", raw]).expect("parse valid think level");
            assert_eq!(parsed.think, expected, "think level `{raw}`");
        }

        let ollama_with_off = CliArgs::parse(["--llm-backend", "ollama", "--think", "off"])
            .expect("--llm-backend ollama with explicit --think off is allowed");
        assert_eq!(
            ollama_with_off.llm_backend,
            LlmBackend::Ollama,
            "ollama backend parsed"
        );
        assert_eq!(
            ollama_with_off.think,
            ThinkLevel::Off,
            "think off allowed with ollama"
        );
    }

    #[test]
    fn rejects_invalid_talos_mcp_and_ollama_incompatible_flags() {
        let invalid_cases: &[&[&str]] = &[
            &["--llm-backend"],
            &["--llm-backend="],
            &["--llm-backend", "  "],
            &["--llm-backend", "anthropic"],
            &["--think"],
            &["--think="],
            &["--think", "  "],
            &["--think", "extreme"],
            &["--num-ctx"],
            &["--num-ctx="],
            &["--num-ctx", "  "],
            &["--num-ctx", "0"],
            &["--num-ctx", "-4"],
            &["--num-ctx", "abc"],
            &["--session-db"],
            &["--session-db="],
            &["--session-db", "  \t "],
            &["--session-id"],
            &["--session-id="],
            &["--session-id", "   "],
            &["--mcp"],
            &["--mcp="],
            &["--mcp", "   "],
            &["--mcp", "missing_equals"],
            &["--mcp", "=http://127.0.0.1:8080/mcp"],
            &["--mcp", "bad name=http://127.0.0.1:8080/mcp"],
            &["--mcp", "srv=stdio://local-cmd"],
            &["--mcp", "srv=ftp://127.0.0.1:8080/mcp"],
            &["--mcp", "srv=http://"],
            &["--mcp", "srv=http://127.0.0.1:8080/with space"],
            &["--mcp-config"],
            &["--mcp-config="],
            &["--mcp-config", " \n "],
            // Incompatible Talos-only flags with --llm-backend ollama (both orders).
            &["--llm-backend", "ollama", "--think", "low"],
            &["--think", "on", "--llm-backend=ollama"],
            &["--llm-backend", "ollama", "--num-ctx", "4096"],
            &["--num-ctx=4096", "--llm-backend", "ollama"],
            &["--llm-backend", "ollama", "--session-db", "/tmp/a.db"],
            &["--session-db=/tmp/a.db", "--llm-backend", "ollama"],
            &["--llm-backend", "ollama", "--session-id", "custom"],
            &[
                "--llm-backend",
                "ollama",
                "--session-id",
                DEFAULT_TALOS_SESSION_ID,
            ],
            &[
                "--llm-backend",
                "ollama",
                "--mcp",
                "home=http://127.0.0.1:8080/mcp",
            ],
            &["--llm-backend", "ollama", "--mcp-config", "/tmp/mcp.json"],
        ];

        for argv in invalid_cases {
            let err = CliArgs::parse(argv.iter().copied())
                .expect_err(&format!("invalid argv must fail: {argv:?}"));
            assert!(!err.is_empty(), "error message is non-empty for {argv:?}");
        }

        let stdio_err = CliArgs::parse(["--mcp", "srv=stdio:///usr/bin/mcp"])
            .expect_err("stdio:// must be rejected");
        assert!(
            stdio_err.contains("stdio://"),
            "stdio:// rejection mentions stdio://: {stdio_err}"
        );

        let help = help_text();
        for needle in [
            "--llm-backend",
            "talos",
            "ollama",
            "--think",
            "off",
            "low",
            "medium",
            "high",
            "max",
            "on",
            "--num-ctx",
            "--session-db",
            "--session-id",
            DEFAULT_TALOS_SESSION_ID,
            "--mcp <NAME=URL>",
            "--mcp-config <PATH>",
        ] {
            assert!(help.contains(needle), "help_text must document `{needle}`");
        }
    }

    #[test]
    fn mcp_config_loading_env_resolution_merging_and_secret_redaction() {
        let dir = tempdir().expect("create tempdir");
        let array_cfg = dir.path().join("array-mcp.json");
        let env_secret = "test-bearer-secret-from-env";
        let custom_header_secret = "test-custom-header-secret";

        fs::write(
            &array_cfg,
            format!(
                r#"[
  {{
    "name": "home",
    "url": "http://127.0.0.1:9001/mcp",
    "bearer_token_env": "HOME_MCP_TOKEN",
    "headers": {{
      "X-Workspace": "{custom_header_secret}"
    }}
  }},
  {{
    "name": "notes",
    "url": "https://notes.local/mcp",
    "bearer_token": "test-inline-bearer-token"
  }}
]"#
            ),
        )
        .expect("write array mcp config");

        let resolved = resolve_mcp_servers_with_env(
            Some(&array_cfg),
            &[McpCliServer {
                name: "calendar".to_owned(),
                url: "http://127.0.0.1:9002/mcp".to_owned(),
            }],
            |key| match key {
                "HOME_MCP_TOKEN" => Some(format!("  {env_secret}  ")),
                _ => None,
            },
        )
        .expect("resolve array mcp config and --mcp merge");

        assert_eq!(resolved.len(), 3, "two file servers plus one --mcp server");
        assert_eq!(resolved[0].name, "home", "first server name");
        assert_eq!(
            resolved[0].bearer_token.as_deref(),
            Some(env_secret),
            "bearer_token_env resolves and trims token via injectable closure"
        );
        assert_eq!(
            resolved[0].headers,
            vec![("X-Workspace".to_owned(), custom_header_secret.to_owned())],
            "custom headers preserved"
        );
        assert_eq!(
            resolved[1].bearer_token.as_deref(),
            Some("test-inline-bearer-token"),
            "inline bearer_token preserved"
        );
        assert_eq!(resolved[2].name, "calendar", "CLI --mcp server merged");
        assert_eq!(resolved[2].bearer_token, None, "CLI --mcp has no token");

        // Debug output on McpServerConfig, TalosConfig, TalosLlmClient, and ProductionLlmClient
        // must never expose bearer_token or custom header values.
        let talos_cfg = TalosConfig {
            mcp_servers: resolved.clone(),
            ..TalosConfig::default()
        };
        let cfg_debug = format!("{talos_cfg:?}");
        assert!(
            !cfg_debug.contains(env_secret)
                && !cfg_debug.contains("test-inline-bearer-token")
                && !cfg_debug.contains(custom_header_secret),
            "TalosConfig Debug must redact tokens and header values: {cfg_debug}"
        );
        let prod_client =
            ProductionLlmClient::from_talos(talos_cfg).expect("construct ProductionLlmClient");
        let client_debug = format!("{prod_client:?}");
        assert!(
            !client_debug.contains(env_secret)
                && !client_debug.contains("test-inline-bearer-token")
                && !client_debug.contains(custom_header_secret),
            "ProductionLlmClient Debug must redact tokens and header values"
        );

        // Object wrapper `{"servers": [...]}` also works.
        let obj_cfg = dir.path().join("obj-mcp.json");
        fs::write(
            &obj_cfg,
            r#"{"servers":[{"name":"wiki","url":"http://127.0.0.1:9003/mcp"}]}"#,
        )
        .expect("write object mcp config");
        let obj_resolved = resolve_mcp_servers_with_env(Some(&obj_cfg), &[], |_| None)
            .expect("resolve object wrapper mcp config");
        assert_eq!(obj_resolved.len(), 1, "one server in object wrapper");
        assert_eq!(obj_resolved[0].name, "wiki", "wiki server loaded");
    }

    #[test]
    fn mcp_config_rejects_unset_env_and_duplicate_server_names() {
        let dir = tempdir().expect("create tempdir");
        let array_cfg = dir.path().join("array-mcp.json");
        fs::write(
            &array_cfg,
            r#"[{"name":"home","url":"http://127.0.0.1:9001/mcp","bearer_token_env":"HOME_MCP_TOKEN"}]"#,
        )
        .expect("write array mcp config");
        let obj_cfg = dir.path().join("obj-mcp.json");
        fs::write(
            &obj_cfg,
            r#"{"servers":[{"name":"wiki","url":"http://127.0.0.1:9003/mcp"}]}"#,
        )
        .expect("write object mcp config");

        // Unset / empty bearer_token_env fails closed.
        let err_unset = resolve_mcp_servers_with_env(Some(&array_cfg), &[], |_| None)
            .expect_err("unset env var must fail closed");
        assert!(
            err_unset.to_string().contains("HOME_MCP_TOKEN"),
            "unset env error names missing env var: {err_unset}"
        );
        let err_empty =
            resolve_mcp_servers_with_env(Some(&array_cfg), &[], |_| Some("   ".to_owned()))
                .expect_err("whitespace-only env var must fail closed");
        assert!(
            err_empty.to_string().contains("HOME_MCP_TOKEN"),
            "empty env error names env var: {err_empty}"
        );

        // Duplicate server name across --mcp-config and --mcp fails closed.
        let dup_cross = resolve_mcp_servers_with_env(
            Some(&obj_cfg),
            &[McpCliServer {
                name: "wiki".to_owned(),
                url: "http://127.0.0.1:9999/mcp".to_owned(),
            }],
            |_| None,
        )
        .expect_err("duplicate server name across config and CLI must fail closed");
        assert!(
            dup_cross.to_string().contains("duplicate"),
            "duplicate cross-source error explains conflict: {dup_cross}"
        );

        // Duplicate server names within --mcp fail closed.
        let dup_cli = resolve_mcp_servers_with_env(
            None,
            &[
                McpCliServer {
                    name: "dup".to_owned(),
                    url: "http://127.0.0.1:9001/mcp".to_owned(),
                },
                McpCliServer {
                    name: "dup".to_owned(),
                    url: "http://127.0.0.1:9002/mcp".to_owned(),
                },
            ],
            |_| None,
        )
        .expect_err("duplicate --mcp names must fail closed");
        assert!(
            dup_cli.to_string().contains("duplicate"),
            "duplicate CLI error explains conflict: {dup_cli}"
        );

        // Duplicate server names inside --mcp-config fail closed.
        let dup_file = dir.path().join("dup-file.json");
        fs::write(
            &dup_file,
            r#"[{"name":"same","url":"http://127.0.0.1:1/mcp"},{"name":"same","url":"http://127.0.0.1:2/mcp"}]"#,
        )
        .expect("write duplicate file");
        assert!(
            resolve_mcp_servers_with_env(Some(&dup_file), &[], |_| None).is_err(),
            "duplicate names inside config file must fail closed"
        );
    }

    #[test]
    fn mcp_config_rejects_malformed_inputs_without_leaking_secrets() {
        let dir = tempdir().expect("create tempdir");
        let leaked_token = "ultra-secret-bearer-token-9988";
        let leaked_header = "ultra-secret-header-value-7766";

        let cases: &[(&str, &str)] = &[
            ("unknown-top.json", r#"{"servers":[],"extra":true}"#),
            (
                "unknown-entry.json",
                r#"[{"name":"a","url":"http://127.0.0.1:1/mcp","unknown":1}]"#,
            ),
            (
                "both-tokens.json",
                r#"[{"name":"a","url":"http://127.0.0.1:1/mcp","bearer_token":"ultra-secret-bearer-token-9988","bearer_token_env":"TOK"}]"#,
            ),
            (
                "auth-header-mixed-case.json",
                r#"[{"name":"a","url":"http://127.0.0.1:1/mcp","headers":{"aUtHoRiZaTiOn":"Bearer ultra-secret-header-value-7766"}}]"#,
            ),
            (
                "bad-headers-type.json",
                r#"[{"name":"a","url":"http://127.0.0.1:1/mcp","headers":"ultra-secret-header-value-7766"}]"#,
            ),
            (
                "bad-header-val-type.json",
                r#"[{"name":"a","url":"http://127.0.0.1:1/mcp","headers":{"X-Num":42}}]"#,
            ),
            (
                "bad-header-val-ctrl.json",
                r#"[{"name":"a","url":"http://127.0.0.1:1/mcp","headers":{"X-Bad":"ultra-secret-header-value-7766\nInjected"}}]"#,
            ),
            (
                "bad-token-ctrl.json",
                r#"[{"name":"a","url":"http://127.0.0.1:1/mcp","bearer_token":"ultra-secret-bearer-token-9988\nInjected"}]"#,
            ),
            (
                "stdio-url.json",
                r#"[{"name":"a","url":"stdio:///bin/tool"}]"#,
            ),
            (
                "syntax-err.json",
                r#"[{"name":"a","bearer_token":"ultra-secret-bearer-token-9988", bad json}]"#,
            ),
        ];

        for (file_name, contents) in cases {
            let path = dir.path().join(file_name);
            fs::write(&path, contents).expect("write malformed mcp fixture");
            let err = resolve_mcp_servers_with_env(Some(&path), &[], |_| Some("tok".to_owned()))
                .expect_err(&format!("malformed config {file_name} must fail closed"));
            let err_str = err.to_string();
            assert!(
                !err_str.contains(leaked_token) && !err_str.contains(leaked_header),
                "error for {file_name} must never expose token or header value: {err_str}"
            );
        }
    }

    #[test]
    fn cli_fails_closed_before_session_logs_on_missing_or_invalid_mcp_config() {
        let dir = tempdir().expect("create tempdir");
        let log_dir = dir.path().join("logs");
        fs::create_dir_all(&log_dir).expect("create log dir");
        let log_dir_str = log_dir.to_str().expect("utf-8 log dir").to_owned();
        let missing_mcp = dir.path().join("missing-mcp.json");
        let missing_mcp_str = missing_mcp.to_str().expect("utf-8 path").to_owned();
        let bad_mcp = dir.path().join("bad-mcp.json");
        fs::write(&bad_mcp, r#"{"unknown":1}"#).expect("write bad mcp");
        let bad_mcp_str = bad_mcp.to_str().expect("utf-8 path").to_owned();
        let unset_env_mcp = dir.path().join("unset-env-mcp.json");
        fs::write(
            &unset_env_mcp,
            r#"[{"name":"a","url":"http://127.0.0.1:1/mcp","bearer_token_env":"VOICE_TEST_DEFINITELY_UNSET_MCP_TOKEN_XYZ"}]"#,
        )
        .expect("write unset env mcp");
        let unset_env_mcp_str = unset_env_mcp.to_str().expect("utf-8 path").to_owned();
        let wav_path = dir.path().join("dummy.wav");
        let wav_str = wav_path.to_str().expect("utf-8 wav path").to_owned();

        for argv in [
            vec!["--log-dir", &log_dir_str, "--mcp-config", &missing_mcp_str],
            vec!["--log-dir", &log_dir_str, "--mcp-config", &bad_mcp_str],
            vec![
                "--log-dir",
                &log_dir_str,
                "--mcp-config",
                &unset_env_mcp_str,
            ],
            vec!["--replay", &wav_str, "--mcp-config", &missing_mcp_str],
            vec!["--replay", &wav_str, "--mcp-config", &bad_mcp_str],
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let code = run_cli(argv, &mut stdout, &mut stderr);
            assert_eq!(
                code,
                ExitCode::FAILURE,
                "invalid --mcp-config must fail closed before session log creation"
            );
            assert!(stdout.is_empty(), "failure writes nothing to stdout");
            let err_str = String::from_utf8(stderr).expect("utf-8 stderr");
            assert!(
                err_str.contains("error:") && err_str.contains("MCP"),
                "stderr describes MCP config failure: {err_str}"
            );
            assert!(
                !err_str.contains("session_log="),
                "failure must occur before creating session log"
            );
        }

        let created_logs = fs::read_dir(&log_dir).expect("read log dir").count();
        assert_eq!(
            created_logs, 0,
            "fail-closed --mcp-config error must not create any session log directories"
        );
    }

    #[test]
    fn build_live_config_copies_model_dir_and_maps_the_log_folder() {
        let mut args = CliArgs {
            model_dir: PathBuf::from("/tmp/live-config-models"),
            log_dir: PathBuf::from("/tmp/live-config-logs"),
            no_workspace: true,
            ..CliArgs::default()
        };
        let logged = build_live_config(&args).expect("build logged config");
        assert_eq!(logged.model_dir, args.model_dir, "model_dir is copied");
        assert_eq!(
            logged.session_log_dir,
            Some(args.log_dir.clone()),
            "session_log_dir is the CliArgs log folder by default"
        );

        args.no_log = true;
        let unlogged = build_live_config(&args).expect("build no-log config");
        assert_eq!(
            unlogged.session_log_dir, None,
            "no_log clears session_log_dir"
        );
    }

    #[test]
    fn resolve_talos_store_path_covers_live_no_log_and_replay_modes() {
        let explicit = Path::new("/tmp/explicit/talos.db");
        let live_dir = Path::new("/tmp/sessions/2026-01-01");

        assert_eq!(
            resolve_talos_store_path(Some(explicit), Some(live_dir)),
            Some(explicit.to_path_buf()),
            "explicit --session-db overrides live session dir"
        );
        assert_eq!(
            resolve_talos_store_path(Some(explicit), None),
            Some(explicit.to_path_buf()),
            "explicit --session-db used in --no-log and --replay modes"
        );
        assert_eq!(
            resolve_talos_store_path(None, Some(live_dir)),
            Some(live_dir.join("talos.db")),
            "live logged mode defaults to <session_log_dir>/talos.db"
        );
        assert_eq!(
            resolve_talos_store_path(None, None),
            None,
            "--no-log and --replay default to in-memory None"
        );
    }

    struct NeverCancel;

    impl CancelCheck for NeverCancel {
        fn is_cancelled(&self, _turn_id: TurnId) -> bool {
            false
        }
    }

    fn test_read_http_request(stream: &mut std::net::TcpStream) -> (String, Value) {
        use std::io::Read as _;

        let mut raw = Vec::new();
        let mut buf = [0_u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut buf).expect("read request bytes");
            assert!(n > 0, "client closed before sending full headers");
            raw.extend_from_slice(&buf[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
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

    fn test_write_json_response(stream: &mut std::net::TcpStream, status: &str, body: &Value) {
        let bytes = serde_json::to_vec(body).expect("serialize JSON response");
        let hdr = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        );
        stream.write_all(hdr.as_bytes()).expect("write headers");
        stream.write_all(&bytes).expect("write body");
        stream.flush().expect("flush response");
    }

    fn test_write_ndjson_response(stream: &mut std::net::TcpStream, lines: &[&str]) {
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

    fn spawn_test_ok_mcp_server() -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::thread;
        use std::time::Duration;

        use serde_json::json;

        let ok_mcp_listener = TcpListener::bind("127.0.0.1:0").expect("bind ok mcp listener");
        ok_mcp_listener
            .set_nonblocking(true)
            .expect("set nonblocking");
        let ok_mcp_url = format!(
            "http://{}",
            ok_mcp_listener.local_addr().expect("ok mcp addr")
        );
        let stop_mcp = Arc::new(AtomicBool::new(false));
        let stop_mcp_ok = Arc::clone(&stop_mcp);
        let handle = thread::spawn(move || {
            while !stop_mcp_ok.load(Ordering::SeqCst) {
                match ok_mcp_listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).expect("restore blocking");
                        let (_line, body) = test_read_http_request(&mut stream);
                        let method = body
                            .get("method")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let id = body.get("id").cloned().unwrap_or(Value::Null);
                        match method {
                            "initialize" => test_write_json_response(
                                &mut stream,
                                "200 OK",
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "protocolVersion": "2025-11-25",
                                        "capabilities": {"tools": {}},
                                        "serverInfo": {"name": "home", "version": "1.0"}
                                    }
                                }),
                            ),
                            "notifications/initialized" => {
                                stream
                                    .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                    .expect("write 202");
                            }
                            "tools/list" => test_write_json_response(
                                &mut stream,
                                "200 OK",
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "tools": [{
                                            "name": "lights_status",
                                            "description": "Check lights",
                                            "inputSchema": {"type": "object", "properties": {}}
                                        }]
                                    }
                                }),
                            ),
                            other => panic!("unexpected MCP method {other}"),
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => panic!("ok mcp accept error: {err}"),
                }
            }
        });
        (ok_mcp_url, stop_mcp, handle)
    }

    fn spawn_test_fail_mcp_server(
        secret_token: &'static str,
        secret_header: &'static str,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fail mcp listener");
        let url = format!("http://{}", listener.local_addr().expect("fail mcp addr"));
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept fail mcp");
            let (_line, _body) = test_read_http_request(&mut stream);
            let body = format!("unauthorized token={secret_token} hdr={secret_header}");
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).expect("write 401");
        });
        (url, handle)
    }

    fn spawn_test_talos_ollama_server() -> (String, std::thread::JoinHandle<()>) {
        use serde_json::json;

        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind talos ollama listener");
        let url = format!("http://{}", listener.local_addr().expect("ollama addr"));
        let handle = std::thread::spawn(move || {
            let (mut s0, _) = listener.accept().expect("accept /api/show");
            let (line0, _) = test_read_http_request(&mut s0);
            assert!(
                line0.starts_with("POST /api/show"),
                "expected /api/show, got {line0}"
            );
            test_write_json_response(
                &mut s0,
                "200 OK",
                &json!({
                    "model_info": {
                        "general.architecture": "qwen",
                        "qwen.context_length": 16384
                    }
                }),
            );

            let (mut s1, _) = listener.accept().expect("accept warm_up");
            let (line1, body1) = test_read_http_request(&mut s1);
            assert!(
                line1.starts_with("POST /api/chat") && body1["stream"] == json!(false),
                "expected non-streaming warm_up: {line1} {body1}"
            );
            assert_eq!(
                body1["options"]["num_ctx"],
                json!(16384),
                "warm_up pins clamped num_ctx"
            );
            test_write_json_response(
                &mut s1,
                "200 OK",
                &json!({"message": {"role": "assistant", "content": ""}, "done": true}),
            );

            let (mut s2, _) = listener.accept().expect("accept stream");
            let (_line2, body2) = test_read_http_request(&mut s2);
            assert_eq!(body2["think"], json!("low"), "think level forwarded");
            test_write_ndjson_response(
                &mut s2,
                &[
                    r#"{"message":{"role":"assistant","content":"Talos "},"done":false}"#,
                    "\n",
                    r#"{"message":{"role":"assistant","content":"ready."},"done":true,"done_reason":"stop","prompt_eval_count":12,"eval_count":4}"#,
                    "\n",
                ],
            );
        });
        (url, handle)
    }

    #[test]
    fn production_llm_client_loopback_talos_and_redacted_diagnostics() {
        use std::sync::atomic::Ordering;

        use voice_core::ChatRole;

        let secret_token = "loopback-bearer-secret-42";
        let secret_header = "loopback-header-secret-99";
        let (ok_mcp_url, stop_mcp, ok_mcp_handle) = spawn_test_ok_mcp_server();
        let (fail_mcp_url, fail_mcp_handle) =
            spawn_test_fail_mcp_server(secret_token, secret_header);
        let (talos_ollama_url, talos_ollama_handle) = spawn_test_talos_ollama_server();

        let dir = tempdir().expect("create tempdir");
        let db_path = dir.path().join("talos.db");
        let talos_cfg = TalosConfig {
            base_url: talos_ollama_url,
            think: ThinkLevel::Low,
            session_id: "loopback-sess".to_owned(),
            store_path: Some(db_path.clone()),
            mcp_servers: vec![
                McpServerConfig {
                    name: "home".to_owned(),
                    url: ok_mcp_url,
                    bearer_token: None,
                    headers: Vec::new(),
                },
                McpServerConfig {
                    name: "vault".to_owned(),
                    url: fail_mcp_url,
                    bearer_token: Some(secret_token.to_owned()),
                    headers: vec![("X-Vault".to_owned(), secret_header.to_owned())],
                },
            ],
            ..TalosConfig::default()
        };

        let mut talos_client =
            ProductionLlmClient::from_talos(talos_cfg).expect("build Talos ProductionLlmClient");
        assert_eq!(
            talos_client.backend(),
            LlmBackend::Talos,
            "backend() reports Talos"
        );
        talos_client.warm_up().expect("Talos warm_up succeeds");

        let mut diag_stderr = Vec::new();
        write_llm_startup_diagnostics(&mut diag_stderr, &talos_client)
            .expect("write Talos diagnostics");
        let diag_text = String::from_utf8(diag_stderr).expect("utf-8 diagnostics");
        assert!(
            diag_text.contains("llm_backend=talos")
                && diag_text.contains("think=low")
                && diag_text.contains("num_ctx=16384")
                && diag_text.contains("session_id=loopback-sess")
                && diag_text.contains(&db_path.display().to_string()),
            "diagnostics include backend, think, resolved num_ctx, session_id, and db path: {diag_text}"
        );
        assert!(
            diag_text.contains("mcp_server=home status=connected tools=1 auth=none")
                && diag_text
                    .contains("mcp_server=vault status=failed kind=http_status auth=bearer"),
            "diagnostics include connected and failed MCP summaries: {diag_text}"
        );
        assert!(
            !diag_text.contains(secret_token) && !diag_text.contains(secret_header),
            "diagnostics must redact MCP bearer_token and header secrets: {diag_text}"
        );

        let mut talos_events = Vec::new();
        talos_client
            .stream_response(
                TurnId::new(1),
                &[ChatMessage {
                    role: ChatRole::User,
                    content: "Hello".to_owned(),
                }],
                &NeverCancel,
                &mut |ev| talos_events.push(ev),
            )
            .expect("Talos stream_response succeeds");
        assert_eq!(
            talos_events,
            vec![
                ResponderEvent::TextDelta("Talos ".to_owned()),
                ResponderEvent::TextDelta("ready.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "Talos ProductionLlmClient streams deltas and TurnComplete"
        );

        stop_mcp.store(true, Ordering::SeqCst);
        ok_mcp_handle.join().expect("join ok mcp server");
        fail_mcp_handle.join().expect("join fail mcp server");
        talos_ollama_handle
            .join()
            .expect("join talos ollama server");
    }

    #[test]
    fn production_llm_client_loopback_ollama_fallback_and_diagnostics() {
        use std::net::TcpListener;
        use std::thread;

        use serde_json::json;
        use voice_core::ChatRole;

        let ollama_listener = TcpListener::bind("127.0.0.1:0").expect("bind ollama listener");
        let ollama_url = format!(
            "http://{}",
            ollama_listener.local_addr().expect("ollama addr")
        );
        let ollama_handle = thread::spawn(move || {
            let (mut s0, _) = ollama_listener.accept().expect("accept ollama warm_up");
            let (_line0, body0) = test_read_http_request(&mut s0);
            assert_eq!(
                body0["stream"],
                json!(false),
                "ollama warm_up non-streaming"
            );
            test_write_json_response(
                &mut s0,
                "200 OK",
                &json!({"message": {"role": "assistant", "content": ""}, "done": true}),
            );

            let (mut s1, _) = ollama_listener.accept().expect("accept ollama stream");
            let (_line1, body1) = test_read_http_request(&mut s1);
            assert_eq!(
                body1["stream"],
                json!(true),
                "ollama stream_response streaming"
            );
            test_write_ndjson_response(
                &mut s1,
                &[r#"{"message":{"role":"assistant","content":"Ollama ok."},"done":true}"#],
            );
        });

        let mut ollama_client = ProductionLlmClient::from_ollama(OllamaConfig {
            base_url: ollama_url,
            ..OllamaConfig::default()
        })
        .expect("build Ollama ProductionLlmClient");
        assert_eq!(
            ollama_client.backend(),
            LlmBackend::Ollama,
            "backend() reports Ollama"
        );
        ollama_client.warm_up().expect("Ollama warm_up succeeds");

        let mut ollama_diag = Vec::new();
        write_llm_startup_diagnostics(&mut ollama_diag, &ollama_client)
            .expect("write Ollama diagnostics");
        let ollama_diag_text = String::from_utf8(ollama_diag).expect("utf-8 diagnostics");
        assert_eq!(
            ollama_diag_text.trim(),
            "llm_backend=ollama think=off num_ctx=default session_db=none",
            "Ollama diagnostics format matches"
        );

        let mut ollama_events = Vec::new();
        ollama_client
            .stream_response(
                TurnId::new(2),
                &[ChatMessage {
                    role: ChatRole::User,
                    content: "Hi".to_owned(),
                }],
                &NeverCancel,
                &mut |ev| ollama_events.push(ev),
            )
            .expect("Ollama stream_response succeeds");
        assert_eq!(
            ollama_events,
            vec![
                ResponderEvent::TextDelta("Ollama ok.".to_owned()),
                ResponderEvent::TurnComplete,
            ],
            "Ollama ProductionLlmClient streams deltas and TurnComplete"
        );

        ollama_handle.join().expect("join ollama server");
    }

    #[test]
    fn parses_workspace_and_no_workspace_flags_and_rejects_invalid_combinations() {
        let defaults = CliArgs::default();
        assert_eq!(defaults.workspace, None, "default workspace is None");
        assert!(!defaults.no_workspace, "default no_workspace is false");

        let space = CliArgs::parse(["--workspace", "/tmp/ws"]).expect("parse --workspace <DIR>");
        assert_eq!(
            space.workspace,
            Some(PathBuf::from("/tmp/ws")),
            "space-separated --workspace parsed"
        );
        assert!(!space.no_workspace, "no_workspace remains false");

        let equals = CliArgs::parse(["--workspace=/tmp/ws-eq"]).expect("parse --workspace=<DIR>");
        assert_eq!(
            equals.workspace,
            Some(PathBuf::from("/tmp/ws-eq")),
            "equals-separated --workspace= parsed"
        );

        let disabled = CliArgs::parse(["--no-workspace"]).expect("parse --no-workspace");
        assert_eq!(disabled.workspace, None, "workspace remains None");
        assert!(disabled.no_workspace, "no_workspace flag set");

        for bad_argv in [
            &["--workspace"][..],
            &["--workspace="],
            &["--workspace", ""],
            &["--workspace", "  \t "],
            &["--workspace", "/tmp/ws", "--no-workspace"],
            &["--no-workspace", "--workspace", "/tmp/ws"],
            &["--llm-backend", "ollama", "--workspace", "/tmp/ws"],
            &["--workspace=/tmp/ws", "--llm-backend", "ollama"],
            &["--llm-backend", "ollama", "--no-workspace"],
            &["--no-workspace", "--llm-backend=ollama"],
        ] {
            let err = CliArgs::parse(bad_argv.iter().copied())
                .expect_err(&format!("invalid workspace argv must fail: {bad_argv:?}"));
            assert!(
                !err.is_empty(),
                "error message is non-empty for {bad_argv:?}"
            );
        }

        let help = help_text();
        for needle in [
            "--workspace <DIR>",
            "--no-workspace",
            "read_file",
            "list_files",
            "search_files",
            "current working directory",
            "--llm-backend ollama",
        ] {
            assert!(help.contains(needle), "help_text must document `{needle}`");
        }
    }

    #[test]
    fn workspace_config_wiring_defaults_to_cwd_and_fails_closed_before_session_logs() {
        let dir = tempdir().expect("create tempdir");
        let fresh_home = dir.path().join("fresh-home");
        let ws_dir = dir.path().join("workspace");
        fs::create_dir_all(&ws_dir).expect("create workspace dir");

        // Default Talos mode resolves workspace_root to std::env::current_dir().
        let expected_cwd = std::env::current_dir().expect("resolve current_dir");
        let default_cfg =
            build_live_config_with_env(&CliArgs::default(), None, Some(fresh_home.as_os_str()))
                .expect("default Talos config resolves cwd");
        let ProductionLlmConfig::Talos(default_talos) = default_cfg.llm else {
            panic!("default backend is Talos");
        };
        assert_eq!(
            default_talos.workspace_root,
            Some(expected_cwd),
            "default TalosConfig::workspace_root is current_dir"
        );

        // Explicit --workspace overrides cwd.
        let explicit_args = CliArgs::parse([
            "--workspace",
            ws_dir.to_str().expect("utf-8 workspace path"),
        ])
        .expect("parse explicit --workspace");
        let explicit_cfg =
            build_live_config_with_env(&explicit_args, None, Some(fresh_home.as_os_str()))
                .expect("explicit --workspace validates");
        let ProductionLlmConfig::Talos(explicit_talos) = explicit_cfg.llm else {
            panic!("explicit backend is Talos");
        };
        assert_eq!(
            explicit_talos.workspace_root,
            Some(ws_dir),
            "explicit --workspace populates TalosConfig::workspace_root"
        );

        // --no-workspace sets workspace_root to None.
        let no_ws_args = CliArgs::parse(["--no-workspace"]).expect("parse --no-workspace");
        let no_ws_cfg = build_live_config_with_env(&no_ws_args, None, Some(fresh_home.as_os_str()))
            .expect("--no-workspace builds config");
        let ProductionLlmConfig::Talos(no_ws_talos) = no_ws_cfg.llm else {
            panic!("no-workspace backend is Talos");
        };
        assert_eq!(
            no_ws_talos.workspace_root, None,
            "--no-workspace sets workspace_root to None"
        );

        // Direct CliArgs conflict fails closed in config builder.
        let combined_args = CliArgs {
            workspace: Some(dir.path().to_path_buf()),
            no_workspace: true,
            ..CliArgs::default()
        };
        let combined_err =
            build_live_config_with_env(&combined_args, None, Some(fresh_home.as_os_str()));
        assert!(
            matches!(combined_err, Err(PortError::Failed(_))),
            "direct CliArgs workspace + no_workspace conflict fails closed"
        );

        // Invalid --workspace (missing dir or regular file) fails closed before session log creation.
        let log_dir = dir.path().join("logs");
        fs::create_dir_all(&log_dir).expect("create log dir");
        let log_dir_str = log_dir.to_str().expect("utf-8 log dir").to_owned();
        let missing_ws = dir.path().join("missing-ws");
        let missing_ws_str = missing_ws.to_str().expect("utf-8 missing ws").to_owned();
        let file_ws = dir.path().join("not-a-dir.txt");
        fs::write(&file_ws, "hi").expect("write file");
        let file_ws_str = file_ws.to_str().expect("utf-8 file ws").to_owned();
        let wav_path = dir.path().join("dummy.wav");
        let wav_str = wav_path.to_str().expect("utf-8 wav path").to_owned();

        for argv in [
            vec!["--log-dir", &log_dir_str, "--workspace", &missing_ws_str],
            vec!["--log-dir", &log_dir_str, "--workspace", &file_ws_str],
            vec!["--replay", &wav_str, "--workspace", &missing_ws_str],
            vec!["--replay", &wav_str, "--workspace", &file_ws_str],
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let code = run_cli(argv, &mut stdout, &mut stderr);
            assert_eq!(
                code,
                ExitCode::FAILURE,
                "invalid --workspace must fail closed before session log creation"
            );
            assert!(stdout.is_empty(), "failure writes nothing to stdout");
            let err_str = String::from_utf8(stderr).expect("utf-8 stderr");
            assert!(
                err_str.contains("error:") && err_str.contains("--workspace"),
                "stderr describes invalid --workspace: {err_str}"
            );
            assert!(
                !err_str.contains("session_log="),
                "failure must occur before creating session log"
            );
        }

        let created_logs = fs::read_dir(&log_dir).expect("read log dir").count();
        assert_eq!(
            created_logs, 0,
            "fail-closed --workspace error must not create any session log directories"
        );
    }

    #[cfg(unix)]
    struct RestorePermissionsOnDrop {
        path: PathBuf,
        mode: u32,
    }

    #[cfg(unix)]
    impl Drop for RestorePermissionsOnDrop {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            drop(fs::set_permissions(
                &self.path,
                fs::Permissions::from_mode(self.mode),
            ));
        }
    }

    #[cfg(unix)]
    fn make_unreadable_guard(path: &Path) -> RestorePermissionsOnDrop {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o000)).expect("chmod 000 test file");
        RestorePermissionsOnDrop {
            path: path.to_path_buf(),
            mode: 0o644,
        }
    }

    fn assert_prompts_match_both_backends(
        args: &CliArgs,
        cwd: &Path,
        home: &Path,
        expected_sys: &str,
        expected_eff: Option<&str>,
        context: &str,
    ) {
        let mut talos_args = args.clone();
        talos_args.llm_backend = LlmBackend::Talos;
        talos_args.no_workspace = true;
        let talos_cfg =
            build_live_config_with_cwd_and_env(&talos_args, cwd, None, Some(home.as_os_str()))
                .expect("build Talos config");
        let ProductionLlmConfig::Talos(talos_inner) = talos_cfg.llm else {
            panic!("expected TalosConfig");
        };

        let mut ollama_args = args.clone();
        ollama_args.llm_backend = LlmBackend::Ollama;
        ollama_args.no_workspace = false;
        let ollama_cfg =
            build_live_config_with_cwd_and_env(&ollama_args, cwd, None, Some(home.as_os_str()))
                .expect("build Ollama config");
        let ProductionLlmConfig::Ollama(ollama_inner) = ollama_cfg.llm else {
            panic!("expected OllamaConfig");
        };

        assert_eq!(
            talos_inner.system_prompt, expected_sys,
            "Talos system_prompt mismatch ({context})"
        );
        assert_eq!(
            ollama_inner.system_prompt, expected_sys,
            "Ollama system_prompt mismatch ({context})"
        );
        if let Some(eff) = expected_eff {
            assert_eq!(
                talos_inner.effective_system_prompt(),
                eff,
                "Talos effective_system_prompt mismatch ({context})"
            );
            assert_eq!(
                ollama_inner.effective_system_prompt(),
                eff,
                "Ollama effective_system_prompt mismatch ({context})"
            );
        }
    }

    fn assert_bad_cwds_fail_closed(bad_cwds: &[PathBuf], log_dir: &Path, wav_path: &Path) {
        for bad_cwd in bad_cwds {
            for backend in [LlmBackend::Talos, LlmBackend::Ollama] {
                let args = CliArgs {
                    llm_backend: backend,
                    no_workspace: backend == LlmBackend::Talos,
                    log_dir: log_dir.to_path_buf(),
                    ..CliArgs::default()
                };
                let mut out = Vec::new();
                let mut err_buf = Vec::new();
                assert!(
                    matches!(
                        ProductionCliBackend::run_live_in_cwd(
                            &args,
                            bad_cwd,
                            &mut out,
                            &mut err_buf
                        ),
                        Err(PortError::Failed(_))
                    ),
                    "bad <cwd>/AGENTS.md must fail closed on live path for {backend:?}"
                );
                assert!(
                    out.is_empty() && err_buf.is_empty(),
                    "fail-closed live path emits no stdout or session_log= stderr"
                );
                assert!(
                    matches!(
                        ProductionCliBackend::run_replay_in_cwd(&args, bad_cwd, wav_path, &mut out),
                        Err(PortError::Failed(_))
                    ),
                    "bad <cwd>/AGENTS.md must fail closed on replay path for {backend:?}"
                );
            }
        }
    }

    #[test]
    fn parses_context_file_and_system_prompt_flags_and_documents_in_help_text() {
        let defaults = CliArgs::default();
        assert_eq!(defaults.context_file, None, "default context_file is None");
        assert_eq!(
            defaults.system_prompt, None,
            "default system_prompt is None"
        );

        let space = CliArgs::parse([
            "--context-file",
            "docs/context.md",
            "--system-prompt",
            "Speak like a calm copilot.",
        ])
        .expect("parse space-separated flags");
        assert_eq!(
            space.context_file,
            Some(PathBuf::from("docs/context.md")),
            "space-separated --context-file parsed"
        );
        assert_eq!(
            space.system_prompt.as_deref(),
            Some("Speak like a calm copilot."),
            "space-separated --system-prompt parsed"
        );

        let eq = CliArgs::parse([
            "--context-file=/tmp/ctx.md",
            "--system-prompt=Use key=value concisely.",
            "--llm-backend",
            "ollama",
        ])
        .expect("parse equals-separated flags with ollama");
        assert_eq!(eq.llm_backend, LlmBackend::Ollama, "ollama backend parsed");
        assert_eq!(
            eq.context_file,
            Some(PathBuf::from("/tmp/ctx.md")),
            "equals-separated --context-file parsed"
        );
        assert_eq!(
            eq.system_prompt.as_deref(),
            Some("Use key=value concisely."),
            "equals-separated --system-prompt preserves embedded `=`"
        );

        let talos_order = CliArgs::parse([
            "--llm-backend=talos",
            "--system-prompt",
            "Short answers.",
            "--context-file",
            "AGENTS.md",
        ])
        .expect("parse flags with talos");
        assert_eq!(
            talos_order.llm_backend,
            LlmBackend::Talos,
            "talos backend parsed"
        );

        for bad_argv in [
            &["--context-file"][..],
            &["--context-file="],
            &["--context-file", ""],
            &["--context-file", "  \t\n "],
            &["--system-prompt"],
            &["--system-prompt="],
            &["--system-prompt", ""],
            &["--system-prompt", "  \t\n "],
        ] {
            let err = CliArgs::parse(bad_argv.iter().copied())
                .expect_err(&format!("invalid argv must fail: {bad_argv:?}"));
            assert!(
                !err.is_empty(),
                "error message is non-empty for {bad_argv:?}"
            );
        }

        let help = help_text();
        for needle in [
            "--context-file <PATH>",
            "--system-prompt <TEXT>",
            "`AGENTS.md` in the `--workspace` directory, else in the current directory",
            "talos",
            "ollama",
        ] {
            assert!(help.contains(needle), "help_text must document `{needle}`");
        }
    }

    #[test]
    fn context_file_and_system_prompt_reject_following_recognized_options() {
        let recognized_tokens = [
            "-h",
            "--help",
            "--credits",
            "--json",
            "--no-log",
            "--no-workspace",
            "--llm-backend",
            "--llm-provider",
            "--effort",
            "--context-file",
            "--system-prompt",
            "--replay",
            "--workspace",
            "--vocab",
            "--max-turns",
            "--llm-backend=ollama",
            "--think=low",
            "--context-file=AGENTS.md",
            "--system-prompt=hi",
            "--max-turns=2",
        ];

        for flag in ["--system-prompt", "--context-file"] {
            for next_opt in recognized_tokens {
                let err = CliArgs::parse([flag, next_opt]).expect_err(&format!(
                    "{flag} followed by recognized option {next_opt} must fail"
                ));
                assert!(
                    err.contains("requires a value") && err.contains(next_opt),
                    "error for `{flag} {next_opt}` must report missing value and offending option: {err}"
                );
            }

            let mut out = Vec::new();
            let mut err_buf = Vec::new();
            assert_eq!(
                run_cli([flag, "--no-log"], &mut out, &mut err_buf),
                ExitCode::FAILURE,
                "run_cli must fail on `{flag} --no-log`"
            );
            assert!(
                out.is_empty(),
                "failed run_cli must write nothing to stdout"
            );
            let stderr_text = String::from_utf8(err_buf).expect("utf-8 stderr");
            assert!(
                stderr_text.contains("requires a value"),
                "stderr for `{flag} --no-log` must explain missing value: {stderr_text}"
            );
        }
    }

    #[test]
    fn context_file_and_system_prompt_accept_inline_option_literals_and_dashed_values() {
        let inline_prompt = CliArgs::parse(["--system-prompt=--no-log", "--no-log"])
            .expect("inline --system-prompt=--no-log must succeed");
        assert_eq!(
            inline_prompt.system_prompt.as_deref(),
            Some("--no-log"),
            "inline literal option-like system prompt preserved"
        );
        assert!(
            inline_prompt.no_log,
            "subsequent --no-log still takes effect after inline --system-prompt"
        );

        let inline_ctx = CliArgs::parse(["--context-file=--no-log", "--no-log"])
            .expect("inline --context-file=--no-log must succeed");
        assert_eq!(
            inline_ctx.context_file,
            Some(PathBuf::from("--no-log")),
            "inline literal option-like context path preserved"
        );
        assert!(
            inline_ctx.no_log,
            "subsequent --no-log still takes effect after inline --context-file"
        );

        let inline_both = CliArgs::parse([
            "--system-prompt=--llm-backend=ollama",
            "--context-file=--help",
        ])
        .expect("inline option=value literals preserved");
        assert_eq!(
            inline_both.system_prompt.as_deref(),
            Some("--llm-backend=ollama"),
            "inline --system-prompt preserves --llm-backend=ollama"
        );
        assert_eq!(
            inline_both.context_file,
            Some(PathBuf::from("--help")),
            "inline --context-file preserves --help"
        );
        assert_eq!(
            inline_both.llm_backend,
            LlmBackend::Talos,
            "inline literal does not alter llm_backend"
        );
        assert_eq!(
            inline_both.mode,
            CliMode::Live,
            "inline literal does not trigger help mode"
        );

        let dashed_values = CliArgs::parse([
            "--system-prompt",
            "- Keep answers concise.",
            "--context-file",
            "-notes.md",
        ])
        .expect("non-option separate values starting with dash remain accepted");
        assert_eq!(
            dashed_values.system_prompt.as_deref(),
            Some("- Keep answers concise."),
            "separate non-option dash-prefixed prompt accepted"
        );
        assert_eq!(
            dashed_values.context_file,
            Some(PathBuf::from("-notes.md")),
            "separate non-option dash-prefixed context path accepted"
        );
    }

    #[test]
    fn context_loading_auto_loads_cwd_agents_md_without_parent_traversal_and_supports_override() {
        let dir = tempdir().expect("create tempdir");
        let fresh_home = dir.path().join("fresh-home");
        let parent_dir = dir.path().join("repo");
        let child_cwd = parent_dir.join("nested").join("subdir");
        fs::create_dir_all(&child_cwd).expect("create nested cwd");
        fs::write(
            parent_dir.join("AGENTS.md"),
            "Parent context must not leak.",
        )
        .expect("write parent AGENTS.md");

        let default_args = CliArgs {
            no_workspace: true,
            ..CliArgs::default()
        };
        assert_prompts_match_both_backends(
            &default_args,
            &child_cwd,
            &fresh_home,
            DEFAULT_SYSTEM_PROMPT,
            None,
            "absent cwd AGENTS.md does not walk parent dirs",
        );

        let cwd_agents = child_cwd.join("AGENTS.md");
        fs::write(&cwd_agents, "  \n\t \r\n").expect("write blank AGENTS.md");
        assert_prompts_match_both_backends(
            &default_args,
            &child_cwd,
            &fresh_home,
            DEFAULT_SYSTEM_PROMPT,
            None,
            "whitespace-only AGENTS.md appends nothing",
        );

        fs::write(&cwd_agents, "Always pronounce SQLite as sequel-lite.")
            .expect("write cwd AGENTS.md");
        let expected_cwd = format!(
            "{DEFAULT_SYSTEM_PROMPT}\n\nProject context (AGENTS.md):\nAlways pronounce SQLite as sequel-lite."
        );
        assert_prompts_match_both_backends(
            &default_args,
            &child_cwd,
            &fresh_home,
            &expected_cwd,
            None,
            "non-empty cwd AGENTS.md is appended",
        );

        // Relative --context-file overrides <cwd>/AGENTS.md even when AGENTS.md has invalid UTF-8.
        fs::write(&cwd_agents, [0xff_u8, 0xfe]).expect("write invalid UTF-8 AGENTS.md");
        let sub_dir = child_cwd.join("prompts");
        fs::create_dir_all(&sub_dir).expect("create prompts dir");
        fs::write(sub_dir.join("ctx.md"), "Relative override context.")
            .expect("write relative ctx");
        let rel_args = CliArgs {
            no_workspace: true,
            context_file: Some(PathBuf::from("prompts/ctx.md")),
            ..CliArgs::default()
        };
        let expected_rel = format!(
            "{DEFAULT_SYSTEM_PROMPT}\n\nProject context (prompts/ctx.md):\nRelative override context."
        );
        assert_prompts_match_both_backends(
            &rel_args,
            &child_cwd,
            &fresh_home,
            &expected_rel,
            None,
            "relative --context-file resolves against cwd",
        );

        let abs_ctx = dir.path().join("absolute-ctx.md");
        fs::write(&abs_ctx, "Absolute context.").expect("write abs ctx");
        let abs_args = CliArgs {
            no_workspace: true,
            context_file: Some(abs_ctx.clone()),
            ..CliArgs::default()
        };
        let expected_abs = format!(
            "{DEFAULT_SYSTEM_PROMPT}\n\nProject context ({}):\nAbsolute context.",
            abs_ctx.display()
        );
        assert_prompts_match_both_backends(
            &abs_args,
            &child_cwd,
            &fresh_home,
            &expected_abs,
            None,
            "absolute --context-file loads with path label",
        );

        fs::write(&abs_ctx, "").expect("write empty abs ctx");
        assert_prompts_match_both_backends(
            &abs_args,
            &child_cwd,
            &fresh_home,
            DEFAULT_SYSTEM_PROMPT,
            None,
            "empty --context-file appends nothing",
        );
    }

    fn talos_prompt_for(args: &CliArgs, cwd: &Path, home: &Path) -> Result<String, PortError> {
        let mut args = args.clone();
        args.llm_backend = LlmBackend::Talos;
        let cfg = build_live_config_with_cwd_and_env(&args, cwd, None, Some(home.as_os_str()))?;
        let ProductionLlmConfig::Talos(inner) = cfg.llm else {
            panic!("expected TalosConfig");
        };
        Ok(inner.system_prompt)
    }

    #[test]
    fn default_context_file_comes_from_workspace_not_cwd() {
        let dir = tempdir().expect("create tempdir");
        let home = dir.path().join("fresh-home");
        let ws_a = dir.path().join("a");
        let cwd_b = dir.path().join("b");
        fs::create_dir_all(&ws_a).expect("create A");
        fs::create_dir_all(&cwd_b).expect("create B");
        fs::write(ws_a.join("AGENTS.md"), "Workspace A context.").expect("write A");
        fs::write(cwd_b.join("AGENTS.md"), "Cwd B context.").expect("write B");

        let args = CliArgs {
            workspace: Some(ws_a.clone()),
            ..CliArgs::default()
        };
        let prompt = talos_prompt_for(&args, &cwd_b, &home).expect("build");
        assert!(prompt.contains("Workspace A context."), "{prompt}");
        assert!(!prompt.contains("Cwd B context."), "{prompt}");

        // Relative workspace: joined onto the injected cwd. The path climbs to `/` and
        // back down to A so it is valid from the process cwd too (workspace validation).
        let rel: PathBuf = std::iter::repeat_n("..", 40)
            .collect::<PathBuf>()
            .join(ws_a.strip_prefix("/").expect("absolute tempdir"));
        let rel_args = CliArgs {
            workspace: Some(rel),
            ..CliArgs::default()
        };
        let rel_prompt = talos_prompt_for(&rel_args, &cwd_b, &home).expect("build relative");
        assert!(rel_prompt.contains("Workspace A context."), "{rel_prompt}");
        assert!(!rel_prompt.contains("Cwd B context."), "{rel_prompt}");
    }

    #[test]
    fn explicit_context_file_wins_over_workspace_agents_md() {
        let dir = tempdir().expect("create tempdir");
        let home = dir.path().join("fresh-home");
        let ws = dir.path().join("ws");
        let cwd = dir.path().join("cwd");
        fs::create_dir_all(&ws).expect("create ws");
        fs::create_dir_all(&cwd).expect("create cwd");
        fs::write(ws.join("AGENTS.md"), "Workspace AGENTS text.").expect("write ws");
        let explicit = dir.path().join("explicit.md");
        fs::write(&explicit, "Explicit file text.").expect("write explicit");
        let args = CliArgs {
            workspace: Some(ws),
            context_file: Some(explicit),
            ..CliArgs::default()
        };
        let prompt = talos_prompt_for(&args, &cwd, &home).expect("build");
        assert!(prompt.contains("Explicit file text."), "{prompt}");
        assert!(!prompt.contains("Workspace AGENTS text."), "{prompt}");
    }

    #[test]
    fn missing_workspace_agents_md_is_skipped_without_cwd_fallback() {
        let dir = tempdir().expect("create tempdir");
        let home = dir.path().join("fresh-home");
        let ws = dir.path().join("ws");
        let cwd = dir.path().join("cwd");
        fs::create_dir_all(&ws).expect("create ws");
        fs::create_dir_all(&cwd).expect("create cwd");
        fs::write(cwd.join("AGENTS.md"), "Cwd text must not load.").expect("write cwd");
        let args = CliArgs {
            workspace: Some(ws),
            ..CliArgs::default()
        };
        let prompt = talos_prompt_for(&args, &cwd, &home).expect("build");
        assert_eq!(prompt, DEFAULT_SYSTEM_PROMPT);
    }

    #[test]
    fn unreadable_workspace_agents_md_fails_closed() {
        let dir = tempdir().expect("create tempdir");
        let home = dir.path().join("fresh-home");
        let cwd = dir.path().join("cwd");
        fs::create_dir_all(&cwd).expect("create cwd");

        let ws_bad = dir.path().join("ws-bad");
        fs::create_dir_all(&ws_bad).expect("create ws-bad");
        fs::write(ws_bad.join("AGENTS.md"), [0xff_u8, 0xfe]).expect("write invalid utf-8");
        let args = CliArgs {
            workspace: Some(ws_bad),
            ..CliArgs::default()
        };
        assert!(matches!(
            talos_prompt_for(&args, &cwd, &home),
            Err(PortError::Failed(_))
        ));

        let ws_dir = dir.path().join("ws-dir");
        fs::create_dir_all(ws_dir.join("AGENTS.md")).expect("AGENTS.md as directory");
        let dir_args = CliArgs {
            workspace: Some(ws_dir),
            ..CliArgs::default()
        };
        assert!(matches!(
            talos_prompt_for(&dir_args, &cwd, &home),
            Err(PortError::Failed(_))
        ));
    }

    #[test]
    fn system_prompt_composition_preserves_vocab_across_talos_and_ollama() {
        let dir = tempdir().expect("create tempdir");
        let fresh_home = dir.path().join("fresh-home");
        let cwd = dir.path().join("cwd");
        fs::create_dir_all(&cwd).expect("create cwd");

        let vocab_path = dir.path().join("vocab.json");
        fs::write(&vocab_path, r#"{"vocabulary":["Talos","Scriber"]}"#).expect("write vocab");

        let prompt_only = CliArgs {
            no_workspace: true,
            system_prompt: Some("Custom base prompt.".to_owned()),
            ..CliArgs::default()
        };
        assert_prompts_match_both_backends(
            &prompt_only,
            &cwd,
            &fresh_home,
            "Custom base prompt.",
            Some("Custom base prompt."),
            "--system-prompt alone",
        );

        fs::write(cwd.join("AGENTS.md"), "Use concise aerospace terminology.")
            .expect("write AGENTS.md");
        let with_agents_vocab = CliArgs {
            no_workspace: true,
            system_prompt: Some("Custom base prompt.".to_owned()),
            vocab_path: Some(vocab_path.clone()),
            ..CliArgs::default()
        };
        let expected_agents_sys = "Custom base prompt.\n\nProject context (AGENTS.md):\nUse concise aerospace terminology.";
        let expected_agents_eff =
            format!("{expected_agents_sys}\nKnown domain terms: Talos, Scriber");
        assert_prompts_match_both_backends(
            &with_agents_vocab,
            &cwd,
            &fresh_home,
            expected_agents_sys,
            Some(&expected_agents_eff),
            "--system-prompt + AGENTS.md + --vocab",
        );

        let ctx_path = dir.path().join("notes.md");
        fs::write(&ctx_path, "Override context body.").expect("write notes.md");
        let with_ctx_vocab = CliArgs {
            no_workspace: true,
            system_prompt: Some("Another base.".to_owned()),
            context_file: Some(ctx_path.clone()),
            vocab_path: Some(vocab_path),
            ..CliArgs::default()
        };
        let expected_ctx_sys = format!(
            "Another base.\n\nProject context ({}):\nOverride context body.",
            ctx_path.display()
        );
        let expected_ctx_eff = format!("{expected_ctx_sys}\nKnown domain terms: Talos, Scriber");
        assert_prompts_match_both_backends(
            &with_ctx_vocab,
            &cwd,
            &fresh_home,
            &expected_ctx_sys,
            Some(&expected_ctx_eff),
            "--system-prompt + --context-file + --vocab",
        );
    }

    #[test]
    fn context_truncates_at_32kib_on_utf8_char_boundary() {
        let exact = "x".repeat(MAX_CONTEXT_BYTES);
        assert_eq!(
            truncate_context_text(&exact),
            exact,
            "exact 32768 bytes is not truncated"
        );

        let one_over = "y".repeat(MAX_CONTEXT_BYTES.saturating_add(1));
        assert_eq!(
            truncate_context_text(&one_over),
            format!("{}{CONTEXT_TRUNCATION_NOTE}", "y".repeat(MAX_CONTEXT_BYTES)),
            "32769 ASCII bytes truncates at 32768 with note"
        );

        let straddle_prefix = "a".repeat(32_766);
        let straddle = format!("{straddle_prefix}🦀tail");
        assert_eq!(
            truncate_context_text(&straddle),
            format!("{straddle_prefix}{CONTEXT_TRUNCATION_NOTE}"),
            "4-byte emoji straddling 32768 truncates cleanly at 32766"
        );

        let two_byte = "é".repeat(20_000);
        assert_eq!(
            truncate_context_text(&two_byte),
            format!("{}{CONTEXT_TRUNCATION_NOTE}", "é".repeat(16_384)),
            "2-byte UTF-8 chars truncate cleanly at 32768 bytes"
        );

        let four_byte_offset = format!("a{}", "🦀".repeat(10_000));
        assert_eq!(
            truncate_context_text(&four_byte_offset),
            format!("a{}{CONTEXT_TRUNCATION_NOTE}", "🦀".repeat(8_191)),
            "offset 4-byte UTF-8 sequence truncates cleanly at 32765 bytes"
        );

        let dir = tempdir().expect("create tempdir");
        let fresh_home = dir.path().join("fresh-home");
        let cwd = dir.path().join("cwd");
        fs::create_dir_all(&cwd).expect("create cwd");
        fs::write(cwd.join("AGENTS.md"), &straddle).expect("write oversized AGENTS.md");
        let trunc_args = CliArgs {
            no_workspace: true,
            ..CliArgs::default()
        };
        let expected_trunc = format!(
            "{DEFAULT_SYSTEM_PROMPT}\n\nProject context (AGENTS.md):\n{straddle_prefix}{CONTEXT_TRUNCATION_NOTE}"
        );
        assert_prompts_match_both_backends(
            &trunc_args,
            &cwd,
            &fresh_home,
            &expected_trunc,
            None,
            "end-to-end 32 KiB UTF-8 truncation",
        );
    }

    #[test]
    fn blank_prompt_and_blank_context_file_fail_closed_before_session_logs() {
        let dir = tempdir().expect("create tempdir");
        let fresh_home = dir.path().join("fresh-home");
        let cwd = dir.path().join("cwd");
        let log_dir = dir.path().join("logs");
        fs::create_dir_all(&cwd).expect("create cwd");
        fs::create_dir_all(&log_dir).expect("create log dir");

        for backend in [LlmBackend::Talos, LlmBackend::Ollama] {
            let blank_prompt = CliArgs {
                llm_backend: backend,
                no_workspace: backend == LlmBackend::Talos,
                system_prompt: Some("  \t\n ".to_owned()),
                ..CliArgs::default()
            };
            assert!(
                matches!(
                    build_live_config_with_cwd_and_env(
                        &blank_prompt,
                        &cwd,
                        None,
                        Some(fresh_home.as_os_str()),
                    ),
                    Err(PortError::Failed(_))
                ),
                "blank CliArgs::system_prompt must fail closed for {backend:?}"
            );

            let blank_ctx = CliArgs {
                llm_backend: backend,
                no_workspace: backend == LlmBackend::Talos,
                context_file: Some(PathBuf::from("   ")),
                ..CliArgs::default()
            };
            assert!(
                matches!(
                    build_live_config_with_cwd_and_env(
                        &blank_ctx,
                        &cwd,
                        None,
                        Some(fresh_home.as_os_str()),
                    ),
                    Err(PortError::Failed(_))
                ),
                "blank CliArgs::context_file must fail closed for {backend:?}"
            );
        }

        let mut backend_impl = ProductionCliBackend;
        let wav_path = dir.path().join("dummy.wav");
        let blank_direct = CliArgs {
            log_dir: log_dir.clone(),
            system_prompt: Some(" \t ".to_owned()),
            ..CliArgs::default()
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        assert!(
            matches!(
                backend_impl.run_live(&blank_direct, &mut stdout, &mut stderr),
                Err(PortError::Failed(_))
            ),
            "ProductionCliBackend::run_live fails closed on blank system_prompt"
        );
        assert!(
            matches!(
                backend_impl.run_replay(&blank_direct, &wav_path, &mut stdout),
                Err(PortError::Failed(_))
            ),
            "ProductionCliBackend::run_replay fails closed on blank system_prompt"
        );
        assert_eq!(
            fs::read_dir(&log_dir).expect("read log dir").count(),
            0,
            "fail-closed blank prompt must not create session logs"
        );
    }

    #[test]
    fn explicit_context_file_errors_fail_closed_in_cli_before_session_logs() {
        let dir = tempdir().expect("create tempdir");
        let log_dir = dir.path().join("logs");
        fs::create_dir_all(&log_dir).expect("create log dir");
        let wav_path = dir.path().join("dummy.wav");

        let missing_ctx = dir.path().join("missing-context.md");
        let dir_ctx = dir.path().join("dir-context");
        fs::create_dir_all(&dir_ctx).expect("create dir-context");
        let bad_utf8_ctx = dir.path().join("bad-utf8-context.md");
        fs::write(&bad_utf8_ctx, [0xff_u8, 0xfe, 0xfd]).expect("write bad utf8 context");
        #[cfg(unix)]
        let unreadable_ctx = dir.path().join("unreadable-context.md");
        #[cfg(unix)]
        fs::write(&unreadable_ctx, "secret").expect("write unreadable context");
        #[cfg(unix)]
        let _ctx_perm_guard = make_unreadable_guard(&unreadable_ctx);

        let log_dir_str = log_dir.to_str().expect("utf-8 log dir").to_owned();
        let wav_str = wav_path.to_str().expect("utf-8 wav path").to_owned();
        let mut invalid_ctx_paths = vec![missing_ctx, dir_ctx, bad_utf8_ctx];
        #[cfg(unix)]
        invalid_ctx_paths.push(unreadable_ctx);

        for bad_ctx in &invalid_ctx_paths {
            let ctx_str = bad_ctx.to_str().expect("utf-8 ctx path");
            for backend_str in ["talos", "ollama"] {
                for argv in [
                    vec![
                        "--llm-backend",
                        backend_str,
                        "--log-dir",
                        &log_dir_str,
                        "--context-file",
                        ctx_str,
                    ],
                    vec![
                        "--llm-backend",
                        backend_str,
                        "--replay",
                        &wav_str,
                        "--context-file",
                        ctx_str,
                    ],
                ] {
                    let mut out = Vec::new();
                    let mut err_buf = Vec::new();
                    assert_eq!(
                        run_cli(argv, &mut out, &mut err_buf),
                        ExitCode::FAILURE,
                        "invalid --context-file must fail closed for {backend_str}"
                    );
                    assert!(out.is_empty(), "failure writes nothing to stdout");
                    let err_text = String::from_utf8(err_buf).expect("utf-8 stderr");
                    assert!(
                        err_text.contains("error:") && err_text.contains("--context-file"),
                        "stderr reports --context-file error: {err_text}"
                    );
                    assert!(
                        !err_text.contains("session_log="),
                        "error must happen before creating session log"
                    );
                }
            }
        }

        assert_eq!(
            fs::read_dir(&log_dir).expect("read log dir").count(),
            0,
            "fail-closed explicit --context-file / blank prompt must not create session logs"
        );
    }

    #[test]
    fn cwd_agents_md_errors_fail_closed_in_live_and_replay_before_session_logs() {
        let dir = tempdir().expect("create tempdir");
        let log_dir = dir.path().join("logs");
        fs::create_dir_all(&log_dir).expect("create log dir");
        let wav_path = dir.path().join("dummy.wav");

        let agents_dir_cwd = dir.path().join("agents-is-dir");
        fs::create_dir_all(agents_dir_cwd.join("AGENTS.md")).expect("create AGENTS.md dir");

        let agents_utf8_cwd = dir.path().join("agents-bad-utf8");
        fs::create_dir_all(&agents_utf8_cwd).expect("create utf8 cwd");
        fs::write(agents_utf8_cwd.join("AGENTS.md"), [0xff_u8, 0xfe])
            .expect("write bad utf8 AGENTS.md");

        let mut bad_cwds = vec![agents_dir_cwd, agents_utf8_cwd];
        #[cfg(unix)]
        let _agents_guard = {
            let agents_unreadable_cwd = dir.path().join("agents-unreadable");
            fs::create_dir_all(&agents_unreadable_cwd).expect("create unreadable cwd");
            let unreadable_agents = agents_unreadable_cwd.join("AGENTS.md");
            fs::write(&unreadable_agents, "unreadable").expect("write unreadable AGENTS.md");
            let guard = make_unreadable_guard(&unreadable_agents);
            bad_cwds.push(agents_unreadable_cwd);
            guard
        };

        assert_bad_cwds_fail_closed(&bad_cwds, &log_dir, &wav_path);

        assert_eq!(
            fs::read_dir(&log_dir).expect("read log dir").count(),
            0,
            "fail-closed <cwd>/AGENTS.md errors must not create session log directories"
        );
    }

    #[test]
    fn parses_language_and_translate_in_any_order_and_documents_them() {
        let defaults = CliArgs::parse(Vec::<String>::new()).expect("defaults");
        assert_eq!(defaults.output_language, Language::English);
        assert!(!defaults.translate);

        for argv in [
            ["--language", "japanese", "--translate"].as_slice(),
            ["--translate", "--language=JAPANESE"].as_slice(),
        ] {
            let args = CliArgs::parse(argv.iter().copied()).expect("parse flags");
            assert_eq!(args.output_language, Language::Japanese);
            assert!(args.translate);
        }

        let help = help_text();
        for needle in ["--language <NAME>", "--translate"] {
            assert!(help.contains(needle), "help_text must document `{needle}`");
        }
    }

    #[test]
    fn rejects_unknown_language_and_translate_without_another_language() {
        let err = CliArgs::parse(["--language", "Klingon"]).expect_err("unknown language");
        for language in Language::ALL {
            assert!(err.contains(language.english_name()), "{err}");
        }
        for argv in [
            ["--translate"].as_slice(),
            ["--translate", "--language", "English"].as_slice(),
        ] {
            let message = CliArgs::parse(argv.iter().copied()).expect_err("needs a language");
            assert!(
                message.contains("--translate") && message.contains("--language"),
                "{message}"
            );
        }
    }

    #[test]
    fn live_config_enforces_reply_language_by_default() {
        let dir = tempdir().expect("create tempdir");
        for argv in [["--input-language", "Japanese"], ["--language", "Japanese"]] {
            let args = CliArgs::parse(argv.into_iter().chain(["--no-workspace"])).expect("parse");
            let config = build_live_config_with_env(&args, None, Some(dir.path().as_os_str()))
                .expect("build config");
            assert!(config.enforce_reply_language);
        }
    }

    #[test]
    fn input_language_parses_reaches_the_live_config_and_is_documented() {
        assert_eq!(CliArgs::default().input_language, Language::English);
        let args = CliArgs::parse(["--input-language", "japanese"]).expect("parse");
        assert_eq!(args.input_language, Language::Japanese);
        let dir = tempdir().expect("create tempdir");
        let args = CliArgs {
            no_workspace: true,
            ..args
        };
        let config = build_live_config_with_env(&args, None, Some(dir.path().as_os_str()))
            .expect("build config");
        assert_eq!(config.input_language, Language::Japanese);

        let err = CliArgs::parse(["--input-language", "Klingon"]).expect_err("unknown language");
        for language in Language::ALL {
            assert!(err.contains(language.english_name()), "{err}");
        }
        assert!(help_text().contains("--input-language <NAME>"));
        assert!(!help_text().contains("stays English"));
    }

    #[test]
    fn second_input_language_parses_reaches_the_live_config_and_is_documented() {
        let dir = tempdir().expect("create tempdir");
        for (argv, expected) in [
            (
                ["--second-input-language", "japanese"].as_slice(),
                Some(Language::Japanese),
            ),
            ([].as_slice(), None),
        ] {
            let args = CliArgs {
                no_workspace: true,
                ..CliArgs::parse(argv.iter().copied()).expect("parse")
            };
            assert_eq!(args.second_input_language, expected);
            let config = build_live_config_with_env(&args, None, Some(dir.path().as_os_str()))
                .expect("build config");
            assert_eq!(config.second_input_language, expected);
        }

        let err =
            CliArgs::parse(["--second-input-language", "Klingon"]).expect_err("unknown language");
        for language in Language::ALL {
            assert!(err.contains(language.english_name()), "{err}");
        }
        assert!(help_text().contains("--second-input-language <NAME>"));
    }

    #[test]
    fn second_input_language_is_refused_with_translate_or_when_repeated() {
        let cases = [
            (
                [
                    "--second-input-language",
                    "Japanese",
                    "--translate",
                    "--language",
                    "German",
                ]
                .as_slice(),
                "`--translate`",
            ),
            (
                [
                    "--input-language",
                    "Japanese",
                    "--second-input-language",
                    "japanese",
                ]
                .as_slice(),
                "`--input-language`",
            ),
            (
                ["--second-input-language", "English"].as_slice(),
                "`--input-language`",
            ),
        ];
        for (argv, other_flag) in cases {
            let err = CliArgs::parse(argv.iter().copied()).expect_err("must be refused");
            assert!(
                err.contains("`--second-input-language`") && err.contains(other_flag),
                "{err}"
            );
        }
    }

    #[test]
    fn end_of_turn_pause_flag_reaches_the_live_config() {
        for argv in [
            ["--end-of-turn-pause-ms", "1000"].as_slice(),
            ["--end-of-turn-pause-ms=1000"].as_slice(),
        ] {
            let args = CliArgs {
                no_workspace: true,
                ..CliArgs::parse(argv.iter().copied()).expect("parse")
            };
            let dir = tempdir().expect("create tempdir");
            let config = build_live_config_with_env(&args, None, Some(dir.path().as_os_str()))
                .expect("build config");
            assert_eq!(config.engine.session.silence_hysteresis_frames, 32);
        }
    }

    #[test]
    fn end_of_turn_pause_defaults_to_the_stock_session() {
        assert_eq!(
            CliArgs::default().end_of_turn_pause_ms,
            DEFAULT_END_OF_TURN_PAUSE_MS
        );
        let args = CliArgs {
            no_workspace: true,
            vocab_path: None,
            ..CliArgs::default()
        };
        let dir = tempdir().expect("create tempdir");
        let config = build_live_config_with_env(&args, None, Some(dir.path().as_os_str()))
            .expect("build config");
        assert_eq!(config.engine.session, voice_core::SessionConfig::default());
    }

    #[test]
    fn end_of_turn_pause_rejects_bad_values_and_is_documented() {
        for argv in [
            ["--end-of-turn-pause-ms", "0"].as_slice(),
            ["--end-of-turn-pause-ms", "-5"].as_slice(),
            ["--end-of-turn-pause-ms", "abc"].as_slice(),
            ["--end-of-turn-pause-ms"].as_slice(),
        ] {
            let err = CliArgs::parse(argv.iter().copied()).expect_err("bad pause");
            assert!(err.contains("--end-of-turn-pause-ms"), "{argv:?}: {err}");
        }
        assert!(help_text().contains("--end-of-turn-pause-ms <MS>"));
    }

    #[test]
    fn translation_needs_two_different_languages() {
        let args = CliArgs::parse(["--translate", "--input-language", "Japanese"])
            .expect("Japanese into English");
        assert_eq!(args.output_language, Language::English);
        for language in ["English", "Japanese"] {
            let message = CliArgs::parse([
                "--translate",
                "--language",
                language,
                "--input-language",
                language,
            ])
            .expect_err("same language");
            assert!(
                message.contains("`--language`") && message.contains("`--input-language`"),
                "{message}"
            );
        }
    }

    #[test]
    fn translate_ignores_backend_context_tool_and_workspace_flags() {
        let dir = tempdir().expect("create tempdir");
        let missing = dir.path().join("missing");
        let missing = missing.to_str().expect("utf-8 path");
        let args = CliArgs::parse([
            "--translate",
            "--language",
            "French",
            "--context-file",
            missing,
            "--mcp-config",
            missing,
            "--workspace",
            missing,
            "--no-workspace",
            "--llm-backend",
            "ollama",
            "--num-ctx",
            "4096",
            "--ollama-model",
            "translator:test",
        ])
        .expect("ignored flags cannot conflict");
        let config = build_live_config_with_env(&args, None, Some(dir.path().as_os_str()))
            .expect("ignored flags are never read");
        assert_eq!(config.output_language, Language::French);
        let ProductionLlmConfig::Translation(translation) = config.llm else {
            panic!("--translate builds ProductionLlmConfig::Translation");
        };
        assert_eq!(translation.model, "translator:test");

        let english = CliArgs {
            translate: true,
            ..CliArgs::default()
        };
        assert!(
            build_live_config_with_env(&english, None, Some(dir.path().as_os_str())).is_err(),
            "direct CliArgs translation into English fails closed"
        );
    }
}
