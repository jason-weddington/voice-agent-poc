//! Command-line argument parsing and live/replay execution for `voice-cli`.

use std::ffi::OsString;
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
use crate::speech::{
    ParakeetTranscriber, SileroVad, ensure_parakeet, ensure_silero_vad, speech_credits,
};
use crate::telemetry::{
    ChannelTelemetryObserver, TelemetryFormat, TurnReport, VecTelemetryObserver,
};
use crate::tts::mlx_worker::DEFAULT_WORKER_SCRIPT;
use crate::tts::{DEFAULT_KOKORO_MODEL, DEFAULT_KOKORO_VOICE, MlxTtsConfig, MlxTtsWorker};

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
    /// Kokoro voice preset identifier.
    pub tts_voice: String,
    /// MLX Kokoro model identifier.
    pub tts_model: String,
    /// Path to `scripts/tts-worker.py`.
    pub tts_script: PathBuf,
    /// Directory where Silero VAD and Parakeet ASR artifacts are stored/verified.
    pub model_dir: PathBuf,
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
            tts_voice: DEFAULT_KOKORO_VOICE.to_owned(),
            tts_model: DEFAULT_KOKORO_MODEL.to_owned(),
            tts_script: PathBuf::from(DEFAULT_WORKER_SCRIPT),
            model_dir: default_model_dir(),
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
        --tts-voice <VOICE>    Kokoro voice preset (default: af_heart)
        --tts-model <MODEL>    MLX TTS model ID (default: mlx-community/Kokoro-82M-bf16)
        --tts-script <PATH>    Path to tts-worker.py (default: scripts/tts-worker.py)
        --model-dir <DIR>      Speech model cache directory (env: VOICE_MODEL_DIR)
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
                    out.tts_voice = take_value(flag, inline, &mut iter)?;
                }
                "--tts-model" => {
                    out.tts_model = take_value(flag, inline, &mut iter)?;
                }
                "--tts-script" => {
                    let val = take_value(flag, inline, &mut iter)?;
                    out.tts_script = PathBuf::from(val);
                }
                "--model-dir" => {
                    let val = take_value(flag, inline, &mut iter)?;
                    out.model_dir = PathBuf::from(val);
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
    /// Executes live 1:1 mode, writing turn telemetry to `stdout`.
    ///
    /// # Errors
    ///
    /// Returns [`PortError`] if loading models, warming Ollama/TTS, opening audio, or running fails.
    fn run_live(
        &mut self,
        args: &CliArgs,
        stdout: &mut dyn Write,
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

fn build_production_configs(
    args: &CliArgs,
) -> Result<(VoiceEngineConfig, OllamaConfig, MlxTtsConfig), PortError> {
    let engine_cfg = VoiceEngineConfig {
        max_turns: args.max_turns,
        ..VoiceEngineConfig::default()
    };
    engine_cfg.validate()?;

    let ollama_cfg = OllamaConfig {
        base_url: args.ollama_url.clone(),
        model: args.ollama_model.clone(),
        ..OllamaConfig::default()
    };
    ollama_cfg.validate()?;

    let tts_cfg = MlxTtsConfig {
        model: args.tts_model.clone(),
        voice: args.tts_voice.clone(),
        script_path: args.tts_script.clone(),
        ..MlxTtsConfig::default()
    };
    tts_cfg.validate()?;

    Ok((engine_cfg, ollama_cfg, tts_cfg))
}

fn prepare_production_ports(
    args: &CliArgs,
    ollama_cfg: OllamaConfig,
    tts_cfg: MlxTtsConfig,
) -> Result<EnginePorts<SileroVad, ParakeetTranscriber, OllamaLlmClient, MlxTtsWorker>, PortError> {
    let noop_progress = |_: u64| {};
    let (vad_path, _) = ensure_silero_vad(&args.model_dir, &noop_progress)?;
    let (asr_path, _) = ensure_parakeet(&args.model_dir, &noop_progress)?;

    let vad = SileroVad::load(vad_path)?;
    let transcriber = ParakeetTranscriber::load_warmed(asr_path, None)?;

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

impl CliBackend for ProductionCliBackend {
    fn run_live(
        &mut self,
        args: &CliArgs,
        stdout: &mut dyn Write,
    ) -> Result<EngineSummary, PortError> {
        let (engine_cfg, ollama_cfg, tts_cfg) = build_production_configs(args)?;
        let ports = prepare_production_ports(args, ollama_cfg, tts_cfg)?;
        let audio = CpalDuplexAudio::open_default(DuplexAudioConfig::default())?;

        let (report_tx, report_rx) = mpsc::channel::<TurnReport>();
        let handle = VoiceEngine::spawn_cpal(
            engine_cfg,
            audio,
            ports,
            ChannelTelemetryObserver::new(report_tx),
        )?;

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
        let (engine_cfg, ollama_cfg, tts_cfg) = build_production_configs(args)?;
        let ports = prepare_production_ports(args, ollama_cfg, tts_cfg)?;

        let summary = run_replay_file_with_ports(
            wav_path,
            engine_cfg,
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
        CliMode::Live => match backend.run_live(&parsed, stdout) {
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
    use voice_core::TurnId;
    use voice_core::{SessionState, TurnOutcome, TurnTimings};

    use super::*;

    #[derive(Default)]
    struct FakeCliBackend {
        live_calls: Vec<CliArgs>,
        replay_calls: Vec<(CliArgs, PathBuf)>,
        fail_with: Option<PortError>,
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
        ) -> Result<EngineSummary, PortError> {
            self.live_calls.push(args.clone());
            if let Some(ref err) = self.fail_with {
                return Err(err.clone());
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
        assert_eq!(parsed.tts_voice, "af_sky", "tts voice");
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
}
