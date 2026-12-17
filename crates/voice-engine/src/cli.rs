//! Command-line argument parsing and live/replay execution for `voice-cli`.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;

use voice_core::ports::PortError;

use crate::MonotonicClock;
use crate::audio::{CpalDuplexAudio, DuplexAudioConfig};
use crate::engine::{EnginePorts, EngineSummary, VoiceEngine, VoiceEngineConfig};
use crate::llm::{DEFAULT_OLLAMA_BASE_URL, DEFAULT_OLLAMA_MODEL, OllamaConfig, OllamaLlmClient};
use crate::replay::{ReplaySummary, run_replay_file_with_ports};
use crate::session_log::{RecordingCaptureHalf, SessionLog, SessionLogObserver, SessionMetadata};
use crate::speech::{
    ParakeetTranscriber, SileroVad, ensure_parakeet, ensure_silero_vad, speech_credits,
};
use crate::telemetry::{
    ChannelTelemetryObserver, TelemetryFormat, TurnReport, VecTelemetryObserver,
};
use crate::tts::mlx_worker::DEFAULT_WORKER_SCRIPT;
use crate::tts::{DEFAULT_QWEN3_1_7B_MODEL, MlxTtsConfig, MlxTtsWorker, resolve_tts_preset};
use crate::vocab::resolve_vocab_source;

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
pub struct CliArgs {
    /// Selected CLI mode.
    pub mode: CliMode,
    /// Base HTTP URL of the local Ollama server.
    pub ollama_url: String,
    /// Ollama model tag.
    pub ollama_model: String,
    /// Optional TTS voice preset identifier (defaults per model when `None`).
    pub tts_voice: Option<String>,
    /// Optional TTS delivery/style instruction prompt forwarded to models that support it.
    pub tts_instruct: Option<String>,
    /// MLX TTS model identifier or resolved preset repository ID.
    pub tts_model: String,
    /// Path to `scripts/tts-worker.py`.
    pub tts_script: PathBuf,
    /// Directory where Silero VAD and Parakeet ASR artifacts are stored/verified.
    pub model_dir: PathBuf,
    /// Base directory where live session logs (`events.jsonl` + `mic.wav`) are created.
    pub log_dir: PathBuf,
    /// Disable persistent live session logging (`events.jsonl` and `mic.wav`).
    pub no_log: bool,
    /// Optional path to a custom vocabulary/pronunciation JSON file (`VOICE_VOCAB_FILE`).
    pub vocab_path: Option<PathBuf>,
    /// Optional maximum number of concluded turns before stopping.
    pub max_turns: Option<usize>,
    /// Emit JSON lines (`true`) instead of human-readable telemetry summaries (`false`).
    pub json: bool,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            mode: CliMode::Live,
            ollama_url: DEFAULT_OLLAMA_BASE_URL.to_owned(),
            ollama_model: DEFAULT_OLLAMA_MODEL.to_owned(),
            tts_voice: None,
            tts_instruct: None,
            tts_model: DEFAULT_QWEN3_1_7B_MODEL.to_owned(),
            tts_script: PathBuf::from(DEFAULT_WORKER_SCRIPT),
            model_dir: default_model_dir(),
            log_dir: default_log_dir(),
            no_log: false,
            vocab_path: default_vocab_path(),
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
    -h, --help                 Show this help message and exit
        --credits              Show third-party speech model attributions and exit
        --replay <WAV>         Run deterministic offline replay on <WAV>
        --ollama-url <URL>     Ollama base HTTP URL (default: http://127.0.0.1:11434)
        --ollama-model <TAG>   Ollama model tag (default: qwen4:35b-a3b-dflash2-nvfp4)
        --tts-voice <VOICE>    TTS voice preset (defaults per model when omitted)
        --tts-instruct <PROMPT>  Optional TTS tone/style instruction prompt (supported models only)
        --tts-model <MODEL>    MLX TTS model ID or alias (qwen3, qwen3-1.7b, qwen3-0.6b, chatterbox, soprano, or low-resource kokoro; default: mlx-community/Qwen3-TTS-12Hz-1.7B-CustomVoice-8bit)
        --tts-script <PATH>    Path to tts-worker.py (default: scripts/tts-worker.py)
        --model-dir <DIR>      Speech model cache directory (env: VOICE_MODEL_DIR)
        --log-dir <DIR>        Live session log directory (env: VOICE_LOG_DIR)
        --no-log               Disable persistent live session logging
        --vocab <PATH>         Custom vocabulary/pronunciation JSON (env: VOICE_VOCAB_FILE)
        --max-turns <N>        Exit cleanly after <N> concluded turns (>= 1)
        --json                 Emit one JSON object per concluded turn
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

impl CliArgs {
    /// Parses CLI arguments (excluding `argv[0]`).
    ///
    /// # Errors
    ///
    /// Returns a human-readable diagnostic message on unknown flags, missing values, invalid
    /// `--max-turns`, or conflicting `--credits` and `--replay` flags.
    pub fn parse<I, S>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let mut out = Self::default();
        let mut saw_credits = false;
        let mut replay_path: Option<PathBuf> = None;
        let mut iter = args
            .into_iter()
            .map(|item| item.into().to_string_lossy().into_owned());

        while let Some(arg) = iter.next() {
            if arg == "-h" || arg == "--help" {
                out.mode = CliMode::Help;
                return Ok(out);
            }
            if arg == "--credits" {
                saw_credits = true;
                continue;
            }
            if arg == "--json" {
                out.json = true;
                continue;
            }
            if arg == "--no-log" {
                out.no_log = true;
                continue;
            }

            let (flag, inline) = match arg.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (arg.as_str(), None),
            };

            match flag {
                "--replay" => {
                    let val = take_value(flag, inline, &mut iter)?;
                    replay_path = Some(PathBuf::from(val));
                }
                "--ollama-url" => {
                    out.ollama_url = take_value(flag, inline, &mut iter)?;
                }
                "--ollama-model" => {
                    out.ollama_model = take_value(flag, inline, &mut iter)?;
                }
                "--tts-voice" => {
                    out.tts_voice = Some(take_value(flag, inline, &mut iter)?);
                }
                "--tts-instruct" => {
                    out.tts_instruct = Some(take_value(flag, inline, &mut iter)?);
                }
                "--tts-model" => {
                    let val = take_value(flag, inline, &mut iter)?;
                    out.tts_model =
                        resolve_tts_preset(&val).map_or(val, |preset| preset.model_id.to_owned());
                }
                "--tts-script" => {
                    let val = take_value(flag, inline, &mut iter)?;
                    out.tts_script = PathBuf::from(val);
                }
                "--model-dir" => {
                    let val = take_value(flag, inline, &mut iter)?;
                    out.model_dir = PathBuf::from(val);
                }
                "--log-dir" => {
                    let val = take_value(flag, inline, &mut iter)?;
                    out.log_dir = PathBuf::from(val);
                }
                "--vocab" => {
                    let val = take_value(flag, inline, &mut iter)?;
                    out.vocab_path = Some(PathBuf::from(val));
                }
                "--max-turns" => {
                    let val = take_value(flag, inline, &mut iter)?;
                    let parsed: usize = val
                        .parse()
                        .map_err(|_| format!("invalid `--max-turns` integer: `{val}`"))?;
                    if parsed == 0 {
                        return Err("`--max-turns` must be at least 1".to_owned());
                    }
                    out.max_turns = Some(parsed);
                }
                other => {
                    return Err(format!(
                        "unknown argument `{other}` (pass --help for usage)"
                    ));
                }
            }
        }

        if saw_credits && replay_path.is_some() {
            return Err("`--credits` and `--replay` cannot be combined".to_owned());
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

/// Production [`CliBackend`] wiring real Silero VAD, Parakeet ASR, Ollama LLM, MLX TTS, and `cpal` audio.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProductionCliBackend;

struct ProductionConfigs {
    engine: VoiceEngineConfig,
    ollama: OllamaConfig,
    tts: MlxTtsConfig,
    asr_vocabulary: Vec<String>,
}

fn build_production_configs_with_env(
    args: &CliArgs,
    env_vocab_file: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<ProductionConfigs, PortError> {
    let vocab = resolve_vocab_source(args.vocab_path.as_deref(), env_vocab_file, home).load()?;
    let asr_vocabulary = vocab.normalized_vocabulary();

    let engine = VoiceEngineConfig {
        max_turns: args.max_turns,
        pronunciation_lexicon: vocab.pronunciation_lexicon(),
        ..VoiceEngineConfig::default()
    };
    engine.validate()?;

    let ollama = OllamaConfig {
        base_url: args.ollama_url.clone(),
        model: args.ollama_model.clone(),
        vocabulary: asr_vocabulary.clone(),
        ..OllamaConfig::default()
    };
    ollama.validate()?;

    let mut tts = MlxTtsConfig::for_model(&args.tts_model, args.tts_voice.as_deref());
    tts.instruct.clone_from(&args.tts_instruct);
    tts.script_path.clone_from(&args.tts_script);
    tts.validate()?;

    Ok(ProductionConfigs {
        engine,
        ollama,
        tts,
        asr_vocabulary,
    })
}

fn build_production_configs(args: &CliArgs) -> Result<ProductionConfigs, PortError> {
    let env_vocab_file = std::env::var_os("VOICE_VOCAB_FILE");
    let home = std::env::var_os("HOME");
    build_production_configs_with_env(args, env_vocab_file.as_deref(), home.as_deref())
}

fn prepare_production_ports(
    args: &CliArgs,
    ollama_cfg: OllamaConfig,
    tts_cfg: MlxTtsConfig,
    asr_vocabulary: &[String],
) -> Result<EnginePorts<SileroVad, ParakeetTranscriber, OllamaLlmClient, MlxTtsWorker>, PortError> {
    let noop_progress = |_: u64| {};
    let (vad_path, _) = ensure_silero_vad(&args.model_dir, &noop_progress)?;
    let (asr_path, _) = ensure_parakeet(&args.model_dir, &noop_progress)?;

    let vad = SileroVad::load(vad_path)?;
    let transcriber =
        ParakeetTranscriber::load_warmed(asr_path, None)?.with_vocabulary(asr_vocabulary);

    let llm = OllamaLlmClient::new(ollama_cfg)?;
    llm.warm_up()?;

    let tts = MlxTtsWorker::spawn(tts_cfg)?;

    Ok(EnginePorts {
        vad,
        transcriber,
        llm,
        tts,
    })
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

fn open_live_session_log(
    args: &CliArgs,
    engine_cfg: &VoiceEngineConfig,
    tts_cfg: &MlxTtsConfig,
    stderr: &mut dyn Write,
) -> Result<SessionLog, PortError> {
    let session_log = SessionLog::create(
        &args.log_dir,
        SessionMetadata {
            ollama_model: args.ollama_model.clone(),
            tts_model: tts_cfg.model.clone(),
            tts_voice: tts_cfg.voice.clone().unwrap_or_default(),
            sample_rate_hz: engine_cfg.session.sample_rate_hz,
        },
    )?;
    writeln!(stderr, "session_log={}", session_log.dir().display())
        .and_then(|()| stderr.flush())
        .map_err(|err| {
            PortError::Failed(format!("failed to write session log path to stderr: {err}"))
        })?;
    Ok(session_log)
}

impl CliBackend for ProductionCliBackend {
    fn run_live(
        &mut self,
        args: &CliArgs,
        stdout: &mut dyn Write,
        stderr: &mut dyn Write,
    ) -> Result<EngineSummary, PortError> {
        let configs = build_production_configs(args)?;
        let session_log = if args.no_log {
            None
        } else {
            Some(open_live_session_log(
                args,
                &configs.engine,
                &configs.tts,
                stderr,
            )?)
        };
        let ports =
            prepare_production_ports(args, configs.ollama, configs.tts, &configs.asr_vocabulary)?;
        let audio = CpalDuplexAudio::open_default(DuplexAudioConfig::default())?;

        let (report_tx, report_rx) = mpsc::channel::<TurnReport>();
        let handle = if let Some(log) = session_log {
            let (events_writer, wav_writer) = log.into_parts();
            let (capture, playback) = audio.split();
            let recording_capture = RecordingCaptureHalf::new(capture, wav_writer);
            let logging_observer =
                SessionLogObserver::new(events_writer, ChannelTelemetryObserver::new(report_tx));
            VoiceEngine::spawn_split(
                configs.engine,
                recording_capture,
                playback,
                ports,
                MonotonicClock::new(),
                logging_observer,
            )?
        } else {
            VoiceEngine::spawn_cpal(
                configs.engine,
                audio,
                ports,
                ChannelTelemetryObserver::new(report_tx),
            )?
        };

        let format = args.telemetry_format();
        while let Ok(report) = report_rx.recv() {
            write_report_line(stdout, &report, format)?;
        }

        handle.join()
    }

    fn run_replay(
        &mut self,
        args: &CliArgs,
        wav_path: &Path,
        stdout: &mut dyn Write,
    ) -> Result<ReplaySummary, PortError> {
        let configs = build_production_configs(args)?;
        let ports =
            prepare_production_ports(args, configs.ollama, configs.tts, &configs.asr_vocabulary)?;

        let summary = run_replay_file_with_ports(
            wav_path,
            configs.engine,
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
    use std::fs;

    use tempfile::tempdir;
    use voice_core::TurnId;
    use voice_core::{SessionState, TurnOutcome, TurnTimings};

    use super::*;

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
                let configs = build_production_configs(args)?;
                let _log = open_live_session_log(args, &configs.engine, &configs.tts, stderr)?;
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
            credits_str.contains("Parakeet TDT 0.6B v3")
                && credits_str.contains("Silero VAD v6.2.0"),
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
                "kokoro-test",
                "--tts-script",
                "custom/worker.py",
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
        assert_eq!(parsed.tts_model, "kokoro-test", "tts model");
        assert_eq!(
            parsed.tts_script,
            PathBuf::from("custom/worker.py"),
            "tts script"
        );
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
    fn build_production_configs_with_env_enforces_precedence_and_wires_all_ports() {
        let dir = tempdir().expect("create tempdir");
        let (cli_path, env_path, home_dir, _default_vocab) = setup_vocab_fixture(dir.path());

        let cli_args = CliArgs {
            vocab_path: Some(cli_path),
            ..CliArgs::default()
        };
        let cli_cfg = build_production_configs_with_env(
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
        assert_eq!(
            cli_cfg.ollama.vocabulary,
            vec!["CliTerm".to_owned()],
            "OllamaConfig vocabulary wired from --vocab"
        );
        assert!(
            cli_cfg
                .ollama
                .effective_system_prompt()
                .contains("Known domain terms: CliTerm"),
            "Ollama effective_system_prompt includes CliTerm"
        );
        assert_eq!(
            cli_cfg.engine.pronunciation_lexicon.rewrite("CliTerm."),
            "See Ell Eye.",
            "VoiceEngineConfig pronunciation_lexicon wired from --vocab"
        );

        let no_cli_args = CliArgs {
            vocab_path: None,
            ..CliArgs::default()
        };
        let env_cfg = build_production_configs_with_env(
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
    fn build_production_configs_with_env_handles_optional_default_and_fallbacks() {
        let dir = tempdir().expect("create tempdir");
        let (_cli_path, _env_path, home_dir, default_vocab) = setup_vocab_fixture(dir.path());
        let no_cli_args = CliArgs {
            vocab_path: None,
            ..CliArgs::default()
        };

        let default_cfg = build_production_configs_with_env(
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
            build_production_configs_with_env(&no_cli_args, None, Some(fresh_home.as_os_str()))
                .expect("missing optional default succeeds");
        assert!(
            missing_default_cfg.asr_vocabulary.is_empty()
                && missing_default_cfg.ollama.vocabulary.is_empty()
                && missing_default_cfg.engine.pronunciation_lexicon.is_empty(),
            "missing optional default produces empty vocab and lexicon"
        );

        fs::write(&default_vocab, "{bad json").expect("corrupt default vocab");
        let Err(bad_default_err) =
            build_production_configs_with_env(&no_cli_args, None, Some(home_dir.as_os_str()))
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
        build_production_configs(args)
            .expect("build production configs")
            .tts
    }

    #[test]
    fn cli_default_tts_preset_and_help_text_use_qwen3_with_kokoro_low_resource() {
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
            default_tts_cfg.lang_code.as_deref(),
            Some(crate::tts::DEFAULT_QWEN3_LANG_CODE),
            "default CliArgs supplies DEFAULT_QWEN3_LANG_CODE"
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
        assert!(
            help.contains("low-resource"),
            "help_text documents kokoro as a supported low-resource preset"
        );
        for alias in [
            "kokoro",
            "qwen3",
            "qwen3-1.7b",
            "qwen3-0.6b",
            "chatterbox",
            "soprano",
        ] {
            assert!(
                help.contains(alias),
                "help_text must document --tts-model alias `{alias}`"
            );
        }
    }

    #[test]
    fn tts_model_alias_resolution_voice_defaults_session_metadata_and_help_text() {
        let cases = [
            (
                "kokoro",
                crate::tts::DEFAULT_KOKORO_MODEL,
                Some(crate::tts::DEFAULT_KOKORO_VOICE),
                Some(crate::tts::DEFAULT_KOKORO_LANG_CODE),
            ),
            (
                "Qwen3",
                crate::tts::DEFAULT_QWEN3_1_7B_MODEL,
                Some(crate::tts::DEFAULT_QWEN3_VOICE),
                Some(crate::tts::DEFAULT_QWEN3_LANG_CODE),
            ),
            (
                "qwen3-1.7b",
                crate::tts::DEFAULT_QWEN3_1_7B_MODEL,
                Some(crate::tts::DEFAULT_QWEN3_VOICE),
                Some(crate::tts::DEFAULT_QWEN3_LANG_CODE),
            ),
            (
                "qwen3-0.6b",
                crate::tts::DEFAULT_QWEN3_0_6B_MODEL,
                Some(crate::tts::DEFAULT_QWEN3_VOICE),
                Some(crate::tts::DEFAULT_QWEN3_LANG_CODE),
            ),
            (
                "chatterbox",
                crate::tts::DEFAULT_CHATTERBOX_MODEL,
                None,
                None,
            ),
            ("soprano", crate::tts::DEFAULT_SOPRANO_MODEL, None, None),
            ("custom-org/custom-tts", "custom-org/custom-tts", None, None),
        ];

        for (raw_model, expected_model, expected_voice, expected_lang) in cases {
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
            assert_eq!(
                tts_cfg.lang_code.as_deref(),
                expected_lang,
                "tts_cfg.lang_code for {raw_model}"
            );
            assert!(
                (tts_cfg.streaming_interval_secs - crate::tts::DEFAULT_STREAMING_INTERVAL_SECS)
                    .abs()
                    < f32::EPSILON,
                "default streaming_interval_secs"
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
                &["--log-dir", log_dir_str, "--tts-model", "kokoro"],
                crate::tts::DEFAULT_KOKORO_MODEL,
                crate::tts::DEFAULT_KOKORO_VOICE,
            ),
            (
                &["--log-dir", log_dir_str, "--tts-model", "chatterbox"],
                crate::tts::DEFAULT_CHATTERBOX_MODEL,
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
    fn build_production_configs_and_cli_wire_and_validate_tts_instruct() {
        let dir = tempdir().expect("create tempdir");
        let fresh_home = dir.path().join("fresh-home");
        let vocab_file = dir.path().join("empty-vocab.json");
        fs::write(&vocab_file, "{}").expect("write empty vocab json");

        let parsed_space = CliArgs::parse(["--tts-instruct", "Speak warmly and calmly."])
            .expect("parse --tts-instruct <PROMPT>");
        let wired_cfg =
            build_production_configs_with_env(&parsed_space, None, Some(fresh_home.as_os_str()))
                .expect("valid tts_instruct wires MlxTtsConfig");
        assert_eq!(
            wired_cfg.tts.instruct.as_deref(),
            Some("Speak warmly and calmly."),
            "build_production_configs_with_env forwards tts_instruct into MlxTtsConfig::instruct"
        );

        let unset_cfg = build_production_configs_with_env(
            &CliArgs::default(),
            None,
            Some(fresh_home.as_os_str()),
        )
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
            build_production_configs_with_env(&blank_args, None, Some(fresh_home.as_os_str()))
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
}
