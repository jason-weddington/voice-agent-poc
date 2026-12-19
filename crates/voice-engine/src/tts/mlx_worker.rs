//! Managed long-lived `mlx-audio` TTS subprocess adapter implementing [`TtsEngine`].

use std::collections::VecDeque;
use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use voice_core::TurnId;
use voice_core::ports::{AudioChunk, CancelCheck, PortError, TtsEngine};

use super::{WorkerCommand, WorkerEvent, WorkerFrame, read_frame, write_command};

/// Default Hugging Face / MLX model identifier for Phase 1 Kokoro TTS.
pub const DEFAULT_KOKORO_MODEL: &str = "mlx-community/Kokoro-82M-bf16";

/// Default Kokoro voice preset identifier.
pub const DEFAULT_KOKORO_VOICE: &str = "af_heart";

/// Default Kokoro language code (`"a"` = American English).
pub const DEFAULT_KOKORO_LANG_CODE: &str = "a";

/// Default Kokoro synthesis speed multiplier.
pub const DEFAULT_KOKORO_SPEED: f32 = 1.0;

/// Default Kokoro output PCM sample rate in hertz.
pub const DEFAULT_KOKORO_SAMPLE_RATE_HZ: u32 = 24_000;

/// Default streaming chunk interval in seconds passed to `tts-worker.py --streaming-interval`.
pub const DEFAULT_STREAMING_INTERVAL_SECS: f32 = 0.4;

/// Canonical Hugging Face / MLX model identifier for `Qwen3-TTS` 1.7B `CustomVoice`.
pub const DEFAULT_QWEN3_1_7B_MODEL: &str = "mlx-community/Qwen3-TTS-12Hz-1.7B-CustomVoice-8bit";

/// Canonical Hugging Face / MLX model identifier for `Qwen3-TTS` 0.6B `CustomVoice`.
pub const DEFAULT_QWEN3_0_6B_MODEL: &str = "mlx-community/Qwen3-TTS-12Hz-0.6B-CustomVoice-8bit";

/// Default `Qwen3-TTS` speaker name.
pub const DEFAULT_QWEN3_VOICE: &str = "ryan";

/// Default `Qwen3-TTS` language name.
pub const DEFAULT_QWEN3_LANG_CODE: &str = "English";

/// Canonical Hugging Face / MLX model identifier for Chatterbox Turbo.
pub const DEFAULT_CHATTERBOX_MODEL: &str = "mlx-community/chatterbox-turbo-8bit";

/// Canonical Hugging Face / MLX model identifier for Soprano 1.1.
pub const DEFAULT_SOPRANO_MODEL: &str = "mlx-community/Soprano-1.1-80M-bf16";

/// Default launcher executable used to run `scripts/tts-worker.py` with PEP 723 dependencies.
pub const DEFAULT_WORKER_PROGRAM: &str = "uv";

/// Default relative path to the Python MLX TTS worker script.
pub const DEFAULT_WORKER_SCRIPT: &str = "scripts/tts-worker.py";

/// Resolved preset defaults for a supported Apache 2.0 / MIT MLX TTS model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TtsModelPreset {
    /// Canonical short CLI alias for this preset.
    pub alias: &'static str,
    /// Canonical Hugging Face / MLX model identifier.
    pub model_id: &'static str,
    /// Default `--voice` passed to `scripts/tts-worker.py`, if required by the model.
    pub default_voice: Option<&'static str>,
    /// Default `--lang-code` passed to `scripts/tts-worker.py`, if required by the model.
    pub default_lang_code: Option<&'static str>,
}

/// Resolves a case-insensitive preset alias (`kokoro`, `qwen3`, `qwen3-1.7b`, `qwen3-0.6b`,
/// `chatterbox`, `soprano`) or canonical preset repository ID to its [`TtsModelPreset`].
#[must_use]
pub fn resolve_tts_preset(model: &str) -> Option<TtsModelPreset> {
    let trimmed = model.trim();
    if trimmed.eq_ignore_ascii_case("kokoro") || trimmed.eq_ignore_ascii_case(DEFAULT_KOKORO_MODEL)
    {
        return Some(TtsModelPreset {
            alias: "kokoro",
            model_id: DEFAULT_KOKORO_MODEL,
            default_voice: Some(DEFAULT_KOKORO_VOICE),
            default_lang_code: Some(DEFAULT_KOKORO_LANG_CODE),
        });
    }
    if trimmed.eq_ignore_ascii_case("qwen3")
        || trimmed.eq_ignore_ascii_case("qwen3-1.7b")
        || trimmed.eq_ignore_ascii_case(DEFAULT_QWEN3_1_7B_MODEL)
    {
        return Some(TtsModelPreset {
            alias: "qwen3-1.7b",
            model_id: DEFAULT_QWEN3_1_7B_MODEL,
            default_voice: Some(DEFAULT_QWEN3_VOICE),
            default_lang_code: Some(DEFAULT_QWEN3_LANG_CODE),
        });
    }
    if trimmed.eq_ignore_ascii_case("qwen3-0.6b")
        || trimmed.eq_ignore_ascii_case(DEFAULT_QWEN3_0_6B_MODEL)
    {
        return Some(TtsModelPreset {
            alias: "qwen3-0.6b",
            model_id: DEFAULT_QWEN3_0_6B_MODEL,
            default_voice: Some(DEFAULT_QWEN3_VOICE),
            default_lang_code: Some(DEFAULT_QWEN3_LANG_CODE),
        });
    }
    if trimmed.eq_ignore_ascii_case("chatterbox")
        || trimmed.eq_ignore_ascii_case(DEFAULT_CHATTERBOX_MODEL)
    {
        return Some(TtsModelPreset {
            alias: "chatterbox",
            model_id: DEFAULT_CHATTERBOX_MODEL,
            default_voice: None,
            default_lang_code: None,
        });
    }
    if trimmed.eq_ignore_ascii_case("soprano")
        || trimmed.eq_ignore_ascii_case(DEFAULT_SOPRANO_MODEL)
    {
        return Some(TtsModelPreset {
            alias: "soprano",
            model_id: DEFAULT_SOPRANO_MODEL,
            default_voice: None,
            default_lang_code: None,
        });
    }
    None
}

const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_SYNTHESIS_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_MAX_STDERR_BYTES: usize = 16 * 1024;
const POLL_SLICE: Duration = Duration::from_millis(10);

/// Configuration for spawning and managing [`MlxTtsWorker`].
#[derive(Debug, Clone, PartialEq)]
pub struct MlxTtsConfig {
    /// Executable invoked to launch the worker (for example `"uv"` or `"python3"`).
    pub program: String,
    /// Leading arguments passed to `program` before `script_path` (for example `["run"]`).
    pub program_args: Vec<String>,
    /// Path to the worker Python script (default `scripts/tts-worker.py`).
    pub script_path: PathBuf,
    /// Additional environment variables passed to the child process.
    pub extra_env: Vec<(String, String)>,
    /// MLX TTS model identifier passed via `--model`.
    pub model: String,
    /// Optional voice preset passed via `--voice` when `Some`.
    pub voice: Option<String>,
    /// Optional language code passed via `--lang-code` when `Some`.
    pub lang_code: Option<String>,
    /// Optional natural-language delivery/style instruction passed via `--instruct` when `Some`.
    pub instruct: Option<String>,
    /// Speech rate multiplier passed via `--speed`. Must be finite and positive.
    pub speed: f32,
    /// Streaming chunk interval in seconds passed via `--streaming-interval`. Must be finite and positive.
    pub streaming_interval_secs: f32,
    /// Maximum wait for startup model load, warm-up, and `ready` event.
    pub startup_timeout: Duration,
    /// Maximum idle wait between stdout frames during clause synthesis.
    pub synthesis_timeout: Duration,
    /// Grace period after `shutdown` before forcing `Child::kill`.
    pub shutdown_timeout: Duration,
    /// Maximum number of trailing stderr bytes retained for crash diagnostics.
    pub max_stderr_bytes: usize,
}

impl Default for MlxTtsConfig {
    fn default() -> Self {
        Self {
            program: DEFAULT_WORKER_PROGRAM.to_owned(),
            program_args: vec!["run".to_owned()],
            script_path: PathBuf::from(DEFAULT_WORKER_SCRIPT),
            extra_env: Vec::new(),
            model: DEFAULT_QWEN3_1_7B_MODEL.to_owned(),
            voice: Some(DEFAULT_QWEN3_VOICE.to_owned()),
            lang_code: Some(DEFAULT_QWEN3_LANG_CODE.to_owned()),
            instruct: None,
            speed: DEFAULT_KOKORO_SPEED,
            streaming_interval_secs: DEFAULT_STREAMING_INTERVAL_SECS,
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
            synthesis_timeout: DEFAULT_SYNTHESIS_TIMEOUT,
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
            max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
        }
    }
}

impl MlxTtsConfig {
    /// Builds a configuration for `model`, resolving known preset aliases/canonical IDs and
    /// applying an optional explicit `voice_override`. Unknown Hugging Face IDs are kept
    /// verbatim with `voice: None` (unless overridden) and `lang_code: None`.
    #[must_use]
    pub fn for_model(model: &str, voice_override: Option<&str>) -> Self {
        if let Some(preset) = resolve_tts_preset(model) {
            return Self {
                model: preset.model_id.to_owned(),
                voice: voice_override
                    .map(str::to_owned)
                    .or_else(|| preset.default_voice.map(str::to_owned)),
                lang_code: preset.default_lang_code.map(str::to_owned),
                ..Self::default()
            };
        }
        Self {
            model: model.to_owned(),
            voice: voice_override.map(str::to_owned),
            lang_code: None,
            ..Self::default()
        }
    }

    /// Validates executable, script path, model parameters, timeouts, and buffer bounds.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if any required string parameter is empty, any `Some`
    /// optional string parameter is blank, `speed` or `streaming_interval_secs` is non-finite
    /// or non-positive, or any timeout or byte limit is zero.
    pub fn validate(&self) -> Result<(), PortError> {
        if self.program.trim().is_empty() {
            return Err(PortError::Failed(
                "MlxTtsConfig program must not be empty".to_owned(),
            ));
        }
        if self.script_path.as_os_str().is_empty() {
            return Err(PortError::Failed(
                "MlxTtsConfig script_path must not be empty".to_owned(),
            ));
        }
        if self.model.trim().is_empty() {
            return Err(PortError::Failed(
                "MlxTtsConfig model must not be empty".to_owned(),
            ));
        }
        if let Some(voice) = &self.voice
            && voice.trim().is_empty()
        {
            return Err(PortError::Failed(
                "MlxTtsConfig voice must not be blank when set".to_owned(),
            ));
        }
        if let Some(lang_code) = &self.lang_code
            && lang_code.trim().is_empty()
        {
            return Err(PortError::Failed(
                "MlxTtsConfig lang_code must not be blank when set".to_owned(),
            ));
        }
        if let Some(instruct) = &self.instruct
            && instruct.trim().is_empty()
        {
            return Err(PortError::Failed(
                "MlxTtsConfig instruct must not be blank when set".to_owned(),
            ));
        }
        if !self.speed.is_finite() || self.speed <= 0.0 {
            return Err(PortError::Failed(
                "MlxTtsConfig speed must be finite and greater than zero".to_owned(),
            ));
        }
        if !self.streaming_interval_secs.is_finite() || self.streaming_interval_secs <= 0.0 {
            return Err(PortError::Failed(
                "MlxTtsConfig streaming_interval_secs must be finite and greater than zero"
                    .to_owned(),
            ));
        }
        if self.startup_timeout.is_zero() {
            return Err(PortError::Failed(
                "MlxTtsConfig startup_timeout must be non-zero".to_owned(),
            ));
        }
        if self.synthesis_timeout.is_zero() {
            return Err(PortError::Failed(
                "MlxTtsConfig synthesis_timeout must be non-zero".to_owned(),
            ));
        }
        if self.shutdown_timeout.is_zero() {
            return Err(PortError::Failed(
                "MlxTtsConfig shutdown_timeout must be non-zero".to_owned(),
            ));
        }
        if self.max_stderr_bytes == 0 {
            return Err(PortError::Failed(
                "MlxTtsConfig max_stderr_bytes must be non-zero".to_owned(),
            ));
        }
        Ok(())
    }

    fn worker_args(&self) -> Vec<OsString> {
        let mut argv: Vec<OsString> = self.program_args.iter().map(OsString::from).collect();
        argv.push(self.script_path.as_os_str().to_os_string());
        argv.push(OsString::from("--model"));
        argv.push(OsString::from(&self.model));
        if let Some(voice) = &self.voice {
            argv.push(OsString::from("--voice"));
            argv.push(OsString::from(voice));
        }
        if let Some(lang_code) = &self.lang_code {
            argv.push(OsString::from("--lang-code"));
            argv.push(OsString::from(lang_code));
        }
        if let Some(instruct) = &self.instruct {
            argv.push(OsString::from("--instruct"));
            argv.push(OsString::from(instruct));
        }
        argv.push(OsString::from("--speed"));
        argv.push(OsString::from(self.speed.to_string()));
        argv.push(OsString::from("--streaming-interval"));
        argv.push(OsString::from(self.streaming_interval_secs.to_string()));
        argv
    }
}

enum StdoutMsg {
    Frame(WorkerFrame),
    Eof,
    Error(PortError),
}

struct RunningWorker {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Option<Receiver<StdoutMsg>>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
    stderr_ring: Arc<Mutex<VecDeque<u8>>>,
    shutdown_timeout: Duration,
}

impl std::fmt::Debug for RunningWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunningWorker")
            .field("pid", &self.child.id())
            .field("shutdown_timeout", &self.shutdown_timeout)
            .finish_non_exhaustive()
    }
}

/// Resolves a bare program name to an absolute path.
///
/// Apps launched from Finder inherit a minimal `PATH`, so after the process
/// `PATH` this also searches the usual per-user install directories. A program
/// containing a path separator is returned unchanged.
fn resolve_program(
    program: &str,
    path: Option<&OsStr>,
    home: Option<&Path>,
) -> Result<PathBuf, PortError> {
    if program.contains(std::path::MAIN_SEPARATOR) || program.contains('/') {
        return Ok(PathBuf::from(program));
    }
    let mut dirs: Vec<PathBuf> = path
        .map(|p| {
            env::split_paths(p)
                .filter(|d| !d.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default();
    if let Some(home) = home {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".cargo/bin"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs.push(PathBuf::from("/usr/local/bin"));
    for dir in &dirs {
        let candidate = dir.join(program);
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
    }
    let searched: Vec<String> = dirs.iter().map(|d| d.display().to_string()).collect();
    Err(PortError::Unavailable(format!(
        "TTS worker executable {program:?} not found; searched: {}",
        searched.join(", ")
    )))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

impl RunningWorker {
    fn start(config: &MlxTtsConfig) -> Result<Self, PortError> {
        let program = resolve_program(
            &config.program,
            env::var_os("PATH").as_deref(),
            env::var_os("HOME").as_deref().map(Path::new),
        )?;
        let mut command = Command::new(&program);
        let _: &mut Command = command
            .args(config.worker_args())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in &config.extra_env {
            let _: &mut Command = command.env(key, value);
        }

        let mut child = command.spawn().map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                PortError::Unavailable(format!(
                    "TTS worker executable {:?} not found: {err}",
                    config.program
                ))
            } else {
                PortError::Unavailable(format!(
                    "failed to spawn TTS worker {:?}: {err}",
                    config.program
                ))
            }
        })?;

        let Some(stdin) = child.stdin.take() else {
            drop(child.kill());
            drop(child.wait());
            return Err(PortError::Failed(
                "TTS worker child stdin pipe was not captured".to_owned(),
            ));
        };
        let Some(stdout) = child.stdout.take() else {
            drop(child.kill());
            drop(child.wait());
            return Err(PortError::Failed(
                "TTS worker child stdout pipe was not captured".to_owned(),
            ));
        };
        let Some(stderr) = child.stderr.take() else {
            drop(child.kill());
            drop(child.wait());
            return Err(PortError::Failed(
                "TTS worker child stderr pipe was not captured".to_owned(),
            ));
        };

        let stderr_ring = Arc::new(Mutex::new(VecDeque::with_capacity(
            config.max_stderr_bytes.min(4096),
        )));
        let stderr_ring_bg = Arc::clone(&stderr_ring);
        let max_stderr_bytes = config.max_stderr_bytes;
        let stderr_thread = thread::spawn(move || {
            drain_stderr(stderr, &stderr_ring_bg, max_stderr_bytes);
        });

        let (tx, rx) = mpsc::channel();
        let stdout_thread = thread::spawn(move || {
            read_stdout_frames(stdout, &tx);
        });

        Ok(Self {
            child,
            stdin: Some(stdin),
            rx: Some(rx),
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
            stderr_ring,
            shutdown_timeout: config.shutdown_timeout,
        })
    }

    fn wait_ready(&mut self, timeout: Duration) -> Result<u32, PortError> {
        let started = Instant::now();
        loop {
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(PortError::Failed(format!(
                    "TTS worker timed out after {timeout:?} waiting for ready"
                )));
            }
            let Some(rx) = self.rx.as_ref() else {
                return Err(PortError::Failed(
                    "TTS worker stdout channel unavailable during startup".to_owned(),
                ));
            };
            match rx.recv_timeout(remaining.min(POLL_SLICE)) {
                Ok(StdoutMsg::Frame(WorkerFrame::Event(WorkerEvent::Ready {
                    sample_rate_hz,
                    ..
                }))) => {
                    if sample_rate_hz == 0 {
                        return Err(PortError::Failed(
                            "TTS worker reported zero sample_rate_hz in ready event".to_owned(),
                        ));
                    }
                    return Ok(sample_rate_hz);
                }
                Ok(StdoutMsg::Frame(WorkerFrame::Event(WorkerEvent::Error {
                    message, ..
                }))) => {
                    return Err(PortError::Failed(format!(
                        "TTS worker startup error: {message}"
                    )));
                }
                Ok(StdoutMsg::Frame(other)) => {
                    return Err(PortError::Failed(format!(
                        "unexpected frame before TTS worker ready: {other:?}"
                    )));
                }
                Ok(StdoutMsg::Eof) | Err(RecvTimeoutError::Disconnected) => {
                    return Err(PortError::Failed(
                        "TTS worker exited before emitting ready".to_owned(),
                    ));
                }
                Ok(StdoutMsg::Error(err)) => {
                    return Err(err);
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Ok(Some(status)) = self.child.try_wait() {
                        return Err(PortError::Failed(format!(
                            "TTS worker exited early during startup ({status})"
                        )));
                    }
                }
            }
        }
    }

    fn send_command(&mut self, command: &WorkerCommand) -> Result<(), PortError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(PortError::Unavailable(
                "TTS worker stdin is already closed".to_owned(),
            ));
        };
        write_command(stdin, command)
    }

    fn stderr_snapshot(&self) -> String {
        snapshot_stderr(&self.stderr_ring)
    }

    fn shutdown_and_reap(mut self) -> (Option<ExitStatus>, String) {
        let status = self.shutdown_inner();
        let stderr = snapshot_stderr(&self.stderr_ring);
        (status, stderr)
    }

    fn shutdown_inner(&mut self) -> Option<ExitStatus> {
        if let Some(mut stdin) = self.stdin.take() {
            drop(write_command(&mut stdin, &WorkerCommand::Shutdown));
            drop(stdin);
        }

        let mut exit_status = self.child.try_wait().unwrap_or_default();

        if exit_status.is_none() {
            let started = Instant::now();
            while started.elapsed() < self.shutdown_timeout {
                match self.child.try_wait() {
                    Ok(Some(status)) => {
                        exit_status = Some(status);
                        break;
                    }
                    Ok(None) => thread::sleep(POLL_SLICE),
                    Err(_) => break,
                }
            }
        }

        if exit_status.is_none() {
            drop(self.child.kill());
            exit_status = self.child.wait().ok();
        }

        drop(self.rx.take());
        if let Some(handle) = self.stdout_thread.take() {
            drop(handle.join());
        }
        if let Some(handle) = self.stderr_thread.take() {
            drop(handle.join());
        }

        exit_status
    }
}

impl Drop for RunningWorker {
    fn drop(&mut self) {
        let _status: Option<ExitStatus> = self.shutdown_inner();
    }
}

/// Managed long-lived local `mlx-audio` TTS worker implementing [`TtsEngine`].
#[derive(Debug)]
pub struct MlxTtsWorker {
    config: MlxTtsConfig,
    sample_rate_hz: u32,
    worker: Option<RunningWorker>,
}

impl MlxTtsWorker {
    /// Validates `config`, spawns the worker process, and waits for its startup `ready` handshake.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Unavailable`] if the worker executable cannot be spawned or
    /// [`PortError::Failed`] if validation, startup warm-up, or readiness fails.
    pub fn spawn(config: MlxTtsConfig) -> Result<Self, PortError> {
        config.validate()?;
        let mut running = RunningWorker::start(&config)?;
        match running.wait_ready(config.startup_timeout) {
            Ok(sample_rate_hz) => Ok(Self {
                config,
                sample_rate_hz,
                worker: Some(running),
            }),
            Err(err) => {
                let (status, stderr) = running.shutdown_and_reap();
                Err(enrich_error_with_context(err, status, &stderr))
            }
        }
    }

    /// Returns the worker configuration.
    #[must_use]
    pub const fn config(&self) -> &MlxTtsConfig {
        &self.config
    }

    /// Returns the output PCM sample rate reported by the worker during startup.
    #[must_use]
    pub const fn sample_rate_hz(&self) -> u32 {
        self.sample_rate_hz
    }

    /// Returns `true` while a live worker handle is active.
    #[must_use]
    pub const fn is_running(&self) -> bool {
        self.worker.is_some()
    }

    /// Returns a bounded UTF-8 lossy snapshot of the worker's recent stderr output.
    #[must_use]
    pub fn stderr_snapshot(&self) -> String {
        self.worker
            .as_ref()
            .map_or_else(String::new, RunningWorker::stderr_snapshot)
    }

    /// Shuts down any existing worker process and spawns a fresh worker instance.
    ///
    /// # Errors
    ///
    /// Propagates any [`PortError`] from spawning or waiting for readiness.
    pub fn restart(&mut self) -> Result<(), PortError> {
        self.shutdown();
        let spawned = Self::spawn(self.config.clone())?;
        self.sample_rate_hz = spawned.sample_rate_hz;
        let mut spawned = spawned;
        self.worker = spawned.worker.take();
        Ok(())
    }

    /// Gracefully shuts down the worker process, falling back to `Child::kill` after timeout.
    pub fn shutdown(&mut self) {
        if let Some(worker) = self.worker.take() {
            drop(worker.shutdown_and_reap());
        }
    }

    fn teardown_with_diagnostics(&mut self, err: PortError) -> PortError {
        if let Some(worker) = self.worker.take() {
            let (status, stderr) = worker.shutdown_and_reap();
            enrich_error_with_context(err, status, &stderr)
        } else {
            err
        }
    }
    fn send_cancel_best_effort(&mut self, turn_id: TurnId) {
        if let Some(worker) = self.worker.as_mut() {
            drop(worker.send_command(&WorkerCommand::Cancel {
                turn_id: turn_id.get(),
            }));
        }
    }

    fn recv_synthesis_msg(&mut self) -> Result<Result<StdoutMsg, RecvTimeoutError>, PortError> {
        let Some(worker_ref) = self.worker.as_ref() else {
            return Err(PortError::Unavailable(
                "MLX TTS worker is not running".to_owned(),
            ));
        };
        let Some(rx) = worker_ref.rx.as_ref() else {
            return Err(self.teardown_with_diagnostics(PortError::Failed(
                "TTS worker stdout channel missing".to_owned(),
            )));
        };
        Ok(rx.recv_timeout(POLL_SLICE))
    }

    fn handle_synthesis_frame(
        &mut self,
        frame: WorkerFrame,
        turn_id: TurnId,
        cancel: &dyn CancelCheck,
        on_chunk: &mut dyn FnMut(AudioChunk),
    ) -> Result<bool, PortError> {
        match frame {
            WorkerFrame::Pcm {
                turn_id: frame_turn,
                chunk,
            } => {
                if frame_turn != turn_id {
                    return Ok(false);
                }
                if cancel.is_cancelled(turn_id) {
                    self.send_cancel_best_effort(turn_id);
                    return Err(PortError::Cancelled);
                }
                on_chunk(chunk);
                if cancel.is_cancelled(turn_id) {
                    self.send_cancel_best_effort(turn_id);
                    return Err(PortError::Cancelled);
                }
                Ok(false)
            }
            WorkerFrame::Event(WorkerEvent::Done { turn_id: ev_turn }) => {
                Ok(ev_turn == turn_id.get())
            }
            WorkerFrame::Event(WorkerEvent::Cancelled { turn_id: ev_turn }) => {
                if ev_turn == turn_id.get() {
                    Err(PortError::Cancelled)
                } else {
                    Ok(false)
                }
            }
            WorkerFrame::Event(WorkerEvent::Error {
                turn_id: ev_turn,
                message,
            }) => {
                if ev_turn.is_none_or(|id| id == turn_id.get()) {
                    let stderr = self.stderr_snapshot();
                    let base = PortError::Failed(format!("TTS worker error: {message}"));
                    Err(enrich_error_with_context(base, None, &stderr))
                } else {
                    Ok(false)
                }
            }
            WorkerFrame::Event(WorkerEvent::Ready { .. }) => Ok(false),
        }
    }
}

impl Drop for MlxTtsWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl TtsEngine for MlxTtsWorker {
    fn synthesize_clause(
        &mut self,
        turn_id: TurnId,
        clause_text: &str,
        cancel: &dyn CancelCheck,
        on_chunk: &mut dyn FnMut(AudioChunk),
    ) -> Result<(), PortError> {
        if cancel.is_cancelled(turn_id) {
            return Err(PortError::Cancelled);
        }
        if clause_text.trim().is_empty() {
            return Ok(());
        }

        let Some(worker) = self.worker.as_mut() else {
            return Err(PortError::Unavailable(
                "MLX TTS worker is not running".to_owned(),
            ));
        };

        if let Ok(Some(status)) = worker.child.try_wait() {
            return Err(self.teardown_with_diagnostics(PortError::Failed(format!(
                "TTS worker exited unexpectedly before synthesis ({status})"
            ))));
        }

        if let Err(err) = worker.send_command(&WorkerCommand::Synth {
            turn_id: turn_id.get(),
            text: clause_text.to_owned(),
        }) {
            return Err(self.teardown_with_diagnostics(err));
        }

        let mut last_progress = Instant::now();
        let synthesis_timeout = self.config.synthesis_timeout;

        loop {
            if cancel.is_cancelled(turn_id) {
                self.send_cancel_best_effort(turn_id);
                return Err(PortError::Cancelled);
            }

            match self.recv_synthesis_msg()? {
                Ok(StdoutMsg::Frame(frame)) => {
                    last_progress = Instant::now();
                    if self.handle_synthesis_frame(frame, turn_id, cancel, on_chunk)? {
                        return Ok(());
                    }
                }
                Ok(StdoutMsg::Eof) | Err(RecvTimeoutError::Disconnected) => {
                    return Err(self.teardown_with_diagnostics(PortError::Failed(
                        "TTS worker stdout closed unexpectedly during synthesis".to_owned(),
                    )));
                }
                Ok(StdoutMsg::Error(err)) => {
                    return Err(self.teardown_with_diagnostics(err));
                }
                Err(RecvTimeoutError::Timeout) => {
                    if last_progress.elapsed() >= synthesis_timeout {
                        return Err(self.teardown_with_diagnostics(PortError::Failed(format!(
                            "TTS worker timed out after {synthesis_timeout:?} during synthesis"
                        ))));
                    }
                }
            }
        }
    }
}

fn drain_stderr<R: Read>(mut reader: R, ring: &Mutex<VecDeque<u8>>, max_bytes: usize) {
    let mut buf = [0_u8; 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(chunk) = buf.get(..n)
                    && let Ok(mut guard) = ring.lock()
                {
                    for &byte in chunk {
                        if guard.len() >= max_bytes {
                            let _discarded: Option<u8> = guard.pop_front();
                        }
                        guard.push_back(byte);
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

fn read_stdout_frames<R: Read>(mut reader: R, tx: &mpsc::Sender<StdoutMsg>) {
    loop {
        match read_frame(&mut reader) {
            Ok(Some(frame)) => {
                if tx.send(StdoutMsg::Frame(frame)).is_err() {
                    break;
                }
            }
            Ok(None) => {
                drop(tx.send(StdoutMsg::Eof));
                break;
            }
            Err(err) => {
                drop(tx.send(StdoutMsg::Error(err)));
                break;
            }
        }
    }
}

fn snapshot_stderr(ring: &Mutex<VecDeque<u8>>) -> String {
    let Ok(guard) = ring.lock() else {
        return String::new();
    };
    let bytes: Vec<u8> = guard.iter().copied().collect();
    String::from_utf8_lossy(&bytes).trim().to_owned()
}

fn enrich_error_with_context(
    err: PortError,
    status: Option<ExitStatus>,
    stderr: &str,
) -> PortError {
    match err {
        PortError::Failed(mut msg) => {
            if let Some(exit) = status {
                msg.push_str(" (exit: ");
                msg.push_str(&exit.to_string());
                msg.push(')');
            }
            if !stderr.is_empty() {
                msg.push_str("; stderr: ");
                msg.push_str(stderr);
            }
            PortError::Failed(msg)
        }
        other @ (PortError::Cancelled | PortError::Unavailable(_)) => other,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::ActiveTurnCancel;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "voice-engine-tts-{prefix}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create temp test directory");
            Self { path: dir }
        }

        fn path(&self) -> &std::path::Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.path));
        }
    }

    fn repo_tts_worker_script() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("scripts")
            .join("tts-worker.py")
    }

    const FAKE_MLX_UTILS_PY: &str = r#"
import json
import os
import sys
import time

# Deliberately noisy stdout at import time (both Python print and raw FD 1 write)
# to verify scripts/tts-worker.py redirects FD 1 to stderr before importing.
print("FAKE_MLX_IMPORT_PRINT_STDOUT", flush=True)
os.write(1, b"FAKE_MLX_IMPORT_RAW_FD1\n")

def _record_call(model_kind, model_name, payload):
    log_path = os.environ.get("FAKE_MLX_CALL_LOG")
    if not log_path:
        return
    entry = {"kind": model_kind, "model": model_name, **payload}
    with open(log_path, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(entry) + "\n")

class FakeResult:
    def __init__(self, audio, sample_rate):
        self.audio = audio
        self.sample_rate = sample_rate

class FakeKokoroModel:
    def __init__(self, model_name):
        self.model_name = model_name

    def generate(self, text, voice="af_heart", speed=1.0, lang_code="a", **kwargs):
        assert not kwargs, f"Kokoro unexpected kwargs: {kwargs}"
        _record_call("kokoro", self.model_name, {
            "text": text,
            "voice": voice,
            "speed": speed,
            "lang_code": lang_code,
        })
        print(f"FAKE_MLX_GENERATE text={text} voice={voice} lang={lang_code}", flush=True)
        if text == "TRIGGER_ERROR":
            print("FAKE_MLX_ERROR_STDERR_DETAIL", file=sys.stderr, flush=True)
            raise RuntimeError("simulated model error")
        if text == "SLOW_STREAM":
            for idx in range(10):
                yield FakeResult([0.1 * (idx + 1), -0.1 * (idx + 1)], 24000)
                time.sleep(0.05)
            return
        yield FakeResult([0.25, -0.25, 0.5, -0.5], 24000)

class FakeQwen3Model:
    def __init__(self, model_name):
        self.model_name = model_name

    def get_supported_speakers(self):
        if "fallback-aiden" in self.model_name:
            return ["Vivian", "Aiden", "Serena"]
        if "fallback-first" in self.model_name:
            return ["Vivian", "Dylan"]
        return ["Vivian", "Serena", "Ryan", "Aiden"]

    def generate(self, text, voice=None, lang_code="Auto", instruct=None, stream=False, streaming_interval=2.0, **kwargs):
        assert not kwargs, f"Qwen3 unexpected kwargs: {kwargs}"
        _record_call("qwen3", self.model_name, {
            "text": text,
            "voice": voice,
            "lang_code": lang_code,
            "instruct": instruct,
            "stream": stream,
            "streaming_interval": streaming_interval,
        })
        print(f"FAKE_MLX_GENERATE text={text} voice={voice} lang={lang_code}", flush=True)
        if text == "TRIGGER_ERROR":
            print("FAKE_MLX_ERROR_STDERR_DETAIL", file=sys.stderr, flush=True)
            raise RuntimeError("simulated model error")
        if text == "SLOW_STREAM":
            for idx in range(10):
                yield FakeResult([0.1 * (idx + 1), -0.1 * (idx + 1)], 24000)
                time.sleep(0.05)
            return
        yield FakeResult([0.1, -0.1], 24000)
        yield FakeResult([0.2, -0.2], 24000)

class FakeChatterboxModel:
    def __init__(self, model_name):
        self.model_name = model_name

    def generate(self, text, stream=False, streaming_interval=2.0, **kwargs):
        assert not kwargs, f"Chatterbox unexpected kwargs: {kwargs}"
        _record_call("chatterbox", self.model_name, {
            "text": text,
            "stream": stream,
            "streaming_interval": streaming_interval,
        })
        if text == "SLOW_STREAM":
            for idx in range(10):
                yield FakeResult([0.1 * (idx + 1), -0.1 * (idx + 1)], 24000)
                time.sleep(0.05)
            return
        yield FakeResult([0.3, -0.3], 24000)
        yield FakeResult([0.4, -0.4], 24000)

class FakeSopranoModel:
    def __init__(self, model_name):
        self.model_name = model_name

    def generate(self, text, **kwargs):
        assert not kwargs, f"Soprano unexpected kwargs: {kwargs}"
        _record_call("soprano", self.model_name, {"text": text})
        yield FakeResult([0.15, -0.15], 32000)

def load_model(model_name):
    print(f"FAKE_MLX_LOAD_MODEL {model_name}", flush=True)
    lowered = model_name.lower()
    if "qwen3" in lowered:
        return FakeQwen3Model(model_name)
    if "chatterbox" in lowered:
        return FakeChatterboxModel(model_name)
    if "soprano" in lowered:
        return FakeSopranoModel(model_name)
    return FakeKokoroModel(model_name)
"#;

    fn write_fake_mlx_audio(root: &std::path::Path) {
        let utils_dir = root.join("mlx_audio").join("tts");
        fs::create_dir_all(&utils_dir).expect("create fake mlx_audio package dir");
        fs::write(root.join("mlx_audio").join("__init__.py"), "").expect("write init");
        fs::write(utils_dir.join("__init__.py"), "").expect("write tts init");
        fs::write(utils_dir.join("utils.py"), FAKE_MLX_UTILS_PY).expect("write fake utils.py");
    }

    fn python_worker_config(pythonpath: &std::path::Path) -> MlxTtsConfig {
        MlxTtsConfig {
            program: "python3".to_owned(),
            program_args: Vec::new(),
            script_path: repo_tts_worker_script(),
            extra_env: vec![(
                "PYTHONPATH".to_owned(),
                pythonpath.to_string_lossy().into_owned(),
            )],
            startup_timeout: Duration::from_secs(5),
            synthesis_timeout: Duration::from_secs(5),
            shutdown_timeout: Duration::from_secs(2),
            ..MlxTtsConfig::default()
        }
    }

    fn python_worker_config_for_model(
        pythonpath: &std::path::Path,
        call_log: &std::path::Path,
        model: &str,
        voice_override: Option<&str>,
    ) -> MlxTtsConfig {
        let mut cfg = MlxTtsConfig::for_model(model, voice_override);
        cfg.program = "python3".to_owned();
        cfg.program_args = Vec::new();
        cfg.script_path = repo_tts_worker_script();
        cfg.extra_env = vec![
            (
                "PYTHONPATH".to_owned(),
                pythonpath.to_string_lossy().into_owned(),
            ),
            (
                "FAKE_MLX_CALL_LOG".to_owned(),
                call_log.to_string_lossy().into_owned(),
            ),
        ];
        cfg.startup_timeout = Duration::from_secs(5);
        cfg.synthesis_timeout = Duration::from_secs(5);
        cfg.shutdown_timeout = Duration::from_secs(2);
        cfg
    }

    fn read_fake_calls(call_log: &std::path::Path) -> Vec<serde_json::Value> {
        let text = fs::read_to_string(call_log).expect("read fake mlx call log");
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("parse fake mlx call JSON"))
            .collect()
    }

    #[test]
    fn config_defaults_and_validation_rejects_invalid_values() {
        let cfg = MlxTtsConfig::default();
        assert_eq!(cfg.program, DEFAULT_WORKER_PROGRAM, "default program");
        assert_eq!(cfg.program_args, vec!["run"], "default program_args");
        assert_eq!(
            cfg.script_path,
            PathBuf::from(DEFAULT_WORKER_SCRIPT),
            "default script path"
        );
        assert_eq!(cfg.model, DEFAULT_QWEN3_1_7B_MODEL, "default model");
        assert_eq!(
            cfg.voice.as_deref(),
            Some(DEFAULT_QWEN3_VOICE),
            "default voice"
        );
        assert_eq!(
            cfg.lang_code.as_deref(),
            Some(DEFAULT_QWEN3_LANG_CODE),
            "default lang_code"
        );
        assert_eq!(cfg.instruct, None, "default instruct is None");
        assert!(
            (cfg.speed - DEFAULT_KOKORO_SPEED).abs() < f32::EPSILON,
            "default speed"
        );
        assert!(
            (cfg.streaming_interval_secs - DEFAULT_STREAMING_INTERVAL_SECS).abs() < f32::EPSILON,
            "default streaming_interval_secs"
        );
        assert!(cfg.validate().is_ok(), "default MlxTtsConfig validates");

        let none_optional = MlxTtsConfig {
            voice: None,
            lang_code: None,
            instruct: None,
            ..MlxTtsConfig::default()
        };
        assert!(
            none_optional.validate().is_ok(),
            "None voice, lang_code, and instruct are permitted"
        );

        let with_instruct = MlxTtsConfig {
            instruct: Some("Warm and crisp.".to_owned()),
            ..MlxTtsConfig::default()
        };
        assert!(
            with_instruct.validate().is_ok(),
            "non-blank instruct validates"
        );
    }

    #[test]
    fn validation_rejects_invalid_values_and_spawn_fails_closed() {
        let invalid_cases = [
            MlxTtsConfig {
                program: String::new(),
                ..MlxTtsConfig::default()
            },
            MlxTtsConfig {
                script_path: PathBuf::new(),
                ..MlxTtsConfig::default()
            },
            MlxTtsConfig {
                model: " ".to_owned(),
                ..MlxTtsConfig::default()
            },
            MlxTtsConfig {
                voice: Some(String::new()),
                ..MlxTtsConfig::default()
            },
            MlxTtsConfig {
                voice: Some("   ".to_owned()),
                ..MlxTtsConfig::default()
            },
            MlxTtsConfig {
                lang_code: Some(String::new()),
                ..MlxTtsConfig::default()
            },
            MlxTtsConfig {
                lang_code: Some(" \t".to_owned()),
                ..MlxTtsConfig::default()
            },
            MlxTtsConfig {
                instruct: Some(String::new()),
                ..MlxTtsConfig::default()
            },
            MlxTtsConfig {
                instruct: Some(" \t\n ".to_owned()),
                ..MlxTtsConfig::default()
            },
            MlxTtsConfig {
                speed: 0.0,
                ..MlxTtsConfig::default()
            },
            MlxTtsConfig {
                speed: f32::NAN,
                ..MlxTtsConfig::default()
            },
            MlxTtsConfig {
                streaming_interval_secs: 0.0,
                ..MlxTtsConfig::default()
            },
            MlxTtsConfig {
                streaming_interval_secs: -0.25,
                ..MlxTtsConfig::default()
            },
            MlxTtsConfig {
                streaming_interval_secs: f32::NAN,
                ..MlxTtsConfig::default()
            },
            MlxTtsConfig {
                streaming_interval_secs: f32::INFINITY,
                ..MlxTtsConfig::default()
            },
            MlxTtsConfig {
                startup_timeout: Duration::ZERO,
                ..MlxTtsConfig::default()
            },
            MlxTtsConfig {
                synthesis_timeout: Duration::ZERO,
                ..MlxTtsConfig::default()
            },
            MlxTtsConfig {
                shutdown_timeout: Duration::ZERO,
                ..MlxTtsConfig::default()
            },
            MlxTtsConfig {
                max_stderr_bytes: 0,
                ..MlxTtsConfig::default()
            },
        ];

        for invalid in invalid_cases {
            assert!(
                matches!(invalid.validate(), Err(PortError::Failed(_))),
                "invalid config must fail validation: {invalid:?}"
            );
            assert!(
                matches!(MlxTtsWorker::spawn(invalid), Err(PortError::Failed(_))),
                "spawn must reject invalid config"
            );
        }
    }

    type PresetCase = (
        &'static str,
        &'static str,
        &'static str,
        Option<&'static str>,
        Option<&'static str>,
    );

    const PRESET_CASES: &[PresetCase] = &[
        (
            "kokoro",
            "kokoro",
            DEFAULT_KOKORO_MODEL,
            Some(DEFAULT_KOKORO_VOICE),
            Some(DEFAULT_KOKORO_LANG_CODE),
        ),
        (
            "KoKoRo",
            "kokoro",
            DEFAULT_KOKORO_MODEL,
            Some(DEFAULT_KOKORO_VOICE),
            Some(DEFAULT_KOKORO_LANG_CODE),
        ),
        (
            "qwen3",
            "qwen3-1.7b",
            DEFAULT_QWEN3_1_7B_MODEL,
            Some(DEFAULT_QWEN3_VOICE),
            Some(DEFAULT_QWEN3_LANG_CODE),
        ),
        (
            "QWEN3-1.7B",
            "qwen3-1.7b",
            DEFAULT_QWEN3_1_7B_MODEL,
            Some(DEFAULT_QWEN3_VOICE),
            Some(DEFAULT_QWEN3_LANG_CODE),
        ),
        (
            "qwen3-0.6b",
            "qwen3-0.6b",
            DEFAULT_QWEN3_0_6B_MODEL,
            Some(DEFAULT_QWEN3_VOICE),
            Some(DEFAULT_QWEN3_LANG_CODE),
        ),
        (
            "Chatterbox",
            "chatterbox",
            DEFAULT_CHATTERBOX_MODEL,
            None,
            None,
        ),
        ("SOPRANO", "soprano", DEFAULT_SOPRANO_MODEL, None, None),
        (
            "mlx-community/kokoro-82m-bf16",
            "kokoro",
            DEFAULT_KOKORO_MODEL,
            Some(DEFAULT_KOKORO_VOICE),
            Some(DEFAULT_KOKORO_LANG_CODE),
        ),
        (
            DEFAULT_QWEN3_1_7B_MODEL,
            "qwen3-1.7b",
            DEFAULT_QWEN3_1_7B_MODEL,
            Some(DEFAULT_QWEN3_VOICE),
            Some(DEFAULT_QWEN3_LANG_CODE),
        ),
        (
            DEFAULT_QWEN3_0_6B_MODEL,
            "qwen3-0.6b",
            DEFAULT_QWEN3_0_6B_MODEL,
            Some(DEFAULT_QWEN3_VOICE),
            Some(DEFAULT_QWEN3_LANG_CODE),
        ),
        (
            DEFAULT_CHATTERBOX_MODEL,
            "chatterbox",
            DEFAULT_CHATTERBOX_MODEL,
            None,
            None,
        ),
        (
            DEFAULT_SOPRANO_MODEL,
            "soprano",
            DEFAULT_SOPRANO_MODEL,
            None,
            None,
        ),
    ];

    #[test]
    fn preset_resolution_and_for_model_cover_aliases_canonical_ids_and_unknown_models() {
        for &(input, alias, model_id, voice, lang_code) in PRESET_CASES {
            let preset = resolve_tts_preset(input).expect("preset must resolve");
            assert_eq!(preset.alias, alias, "alias for {input}");
            assert_eq!(preset.model_id, model_id, "model_id for {input}");
            assert_eq!(preset.default_voice, voice, "default_voice for {input}");
            assert_eq!(
                preset.default_lang_code, lang_code,
                "default_lang_code for {input}"
            );

            let cfg = MlxTtsConfig::for_model(input, None);
            assert_eq!(cfg.model, model_id, "for_model model for {input}");
            assert_eq!(cfg.voice.as_deref(), voice, "for_model voice for {input}");
            assert_eq!(
                cfg.lang_code.as_deref(),
                lang_code,
                "for_model lang_code for {input}"
            );
            assert_eq!(cfg.instruct, None, "for_model instruct is None for {input}");
            assert!(
                cfg.validate().is_ok(),
                "preset config must validate for {input}"
            );
        }

        assert_eq!(
            resolve_tts_preset("custom-org/my-tts-model"),
            None,
            "unknown Hugging Face ID returns None preset"
        );
    }

    #[test]
    fn for_model_handles_voice_overrides_and_unknown_hugging_face_ids() {
        let overridden = MlxTtsConfig::for_model("qwen3", Some("serena"));
        assert_eq!(
            overridden.voice.as_deref(),
            Some("serena"),
            "explicit voice override replaces preset default"
        );
        assert_eq!(
            overridden.lang_code.as_deref(),
            Some(DEFAULT_QWEN3_LANG_CODE),
            "preset lang_code preserved with voice override"
        );

        let custom = MlxTtsConfig::for_model("custom-org/my-tts-model", None);
        assert_eq!(
            custom.model, "custom-org/my-tts-model",
            "unknown Hugging Face ID preserved verbatim"
        );
        assert_eq!(custom.voice, None, "unknown model omits voice");
        assert_eq!(custom.lang_code, None, "unknown model omits lang_code");
        assert_eq!(custom.instruct, None, "unknown model omits instruct");
        assert!(custom.validate().is_ok(), "unknown model config validates");

        let custom_voiced = MlxTtsConfig::for_model("custom-org/my-tts-model", Some("speaker1"));
        assert_eq!(
            custom_voiced.voice.as_deref(),
            Some("speaker1"),
            "unknown model accepts explicit voice override"
        );
    }

    #[test]
    fn worker_argv_includes_streaming_interval_and_omits_none_voice_and_lang_code() {
        let default_args: Vec<String> = MlxTtsConfig::default()
            .worker_args()
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            default_args,
            vec![
                "run",
                DEFAULT_WORKER_SCRIPT,
                "--model",
                DEFAULT_QWEN3_1_7B_MODEL,
                "--voice",
                DEFAULT_QWEN3_VOICE,
                "--lang-code",
                DEFAULT_QWEN3_LANG_CODE,
                "--speed",
                "1",
                "--streaming-interval",
                "0.4",
            ],
            "Default Qwen3 worker argv matches expected flags"
        );

        let kokoro_args: Vec<String> = MlxTtsConfig::for_model("kokoro", None)
            .worker_args()
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            kokoro_args,
            vec![
                "run",
                DEFAULT_WORKER_SCRIPT,
                "--model",
                DEFAULT_KOKORO_MODEL,
                "--voice",
                DEFAULT_KOKORO_VOICE,
                "--lang-code",
                DEFAULT_KOKORO_LANG_CODE,
                "--speed",
                "1",
                "--streaming-interval",
                "0.4",
            ],
            "Kokoro worker argv matches expected flags"
        );

        let chatterbox_args: Vec<String> = MlxTtsConfig::for_model("chatterbox", None)
            .worker_args()
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(
            !chatterbox_args.contains(&"--voice".to_owned())
                && !chatterbox_args.contains(&"--lang-code".to_owned()),
            "Chatterbox argv omits --voice and --lang-code: {chatterbox_args:?}"
        );
        assert!(
            chatterbox_args
                .windows(2)
                .any(|pair| pair == ["--streaming-interval", "0.4"]),
            "Chatterbox argv includes --streaming-interval 0.4: {chatterbox_args:?}"
        );
        assert!(
            !default_args.contains(&"--instruct".to_owned())
                && !kokoro_args.contains(&"--instruct".to_owned())
                && !chatterbox_args.contains(&"--instruct".to_owned()),
            "argv omits --instruct when instruct is None"
        );

        let instructed_args: Vec<String> = MlxTtsConfig {
            instruct: Some("Speak calmly and warmly.".to_owned()),
            ..MlxTtsConfig::default()
        }
        .worker_args()
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
        assert_eq!(
            instructed_args,
            vec![
                "run",
                DEFAULT_WORKER_SCRIPT,
                "--model",
                DEFAULT_QWEN3_1_7B_MODEL,
                "--voice",
                DEFAULT_QWEN3_VOICE,
                "--lang-code",
                DEFAULT_QWEN3_LANG_CODE,
                "--instruct",
                "Speak calmly and warmly.",
                "--speed",
                "1",
                "--streaming-interval",
                "0.4",
            ],
            "MlxTtsConfig::worker_args emits --instruct when instruct is Some"
        );
    }

    fn assert_boot_fd1_isolated(worker: &MlxTtsWorker) {
        let mut stderr_boot = worker.stderr_snapshot();
        for _ in 0..40 {
            if stderr_boot.contains("FAKE_MLX_IMPORT_PRINT_STDOUT")
                && stderr_boot.contains("FAKE_MLX_IMPORT_RAW_FD1")
                && stderr_boot.contains("FAKE_MLX_LOAD_MODEL")
            {
                break;
            }
            thread::sleep(Duration::from_millis(5));
            stderr_boot = worker.stderr_snapshot();
        }
        assert!(
            stderr_boot.contains("FAKE_MLX_IMPORT_PRINT_STDOUT")
                && stderr_boot.contains("FAKE_MLX_IMPORT_RAW_FD1")
                && stderr_boot.contains("FAKE_MLX_LOAD_MODEL"),
            "FD-1 output from mlx_audio must be redirected to stderr: {stderr_boot}"
        );
    }

    fn assert_qwen3_chunks(chunks: &[AudioChunk], label: &str) {
        assert_eq!(chunks.len(), 2, "{label}: two streamed PCM chunks yielded");
        assert_eq!(chunks[0].sample_rate_hz, 24_000, "{label}: chunk 0 rate");
        assert_eq!(chunks[0].pcm, vec![0.1, -0.1], "{label}: chunk 0 PCM");
        assert_eq!(chunks[1].sample_rate_hz, 24_000, "{label}: chunk 1 rate");
        assert_eq!(chunks[1].pcm, vec![0.2, -0.2], "{label}: chunk 1 PCM");
    }

    #[test]
    fn python3_worker_end_to_end_fd1_isolation_cancel_drain_error_and_restart() {
        let temp = TempDir::new("fake-mlx");
        write_fake_mlx_audio(temp.path());
        let cfg = python_worker_config(temp.path());

        let mut worker =
            MlxTtsWorker::spawn(cfg).expect("spawn scripts/tts-worker.py with fake mlx_audio");
        assert!(worker.is_running(), "worker should be running after spawn");
        assert_eq!(
            worker.sample_rate_hz(),
            DEFAULT_KOKORO_SAMPLE_RATE_HZ,
            "ready handshake sets 24 kHz sample rate"
        );
        assert_eq!(
            worker.config().model,
            DEFAULT_QWEN3_1_7B_MODEL,
            "config getter exposes default Qwen3 model"
        );

        // FD-1 isolation: noisy import prints/writes must appear in stderr, not corrupt stdout frames.
        assert_boot_fd1_isolated(&worker);

        // Empty clause short-circuits cleanly.
        let turn1 = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn1);
        let mut chunks = Vec::new();
        worker
            .synthesize_clause(turn1, "   ", &cancel, &mut |chunk| chunks.push(chunk))
            .expect("whitespace clause is a no-op");
        assert!(chunks.is_empty(), "whitespace clause emits no audio");

        // Normal synthesis yields 24 kHz f32 PCM samples from default Qwen3 preset.
        worker
            .synthesize_clause(turn1, "Hello world.", &cancel, &mut |chunk| {
                chunks.push(chunk);
            })
            .expect("normal clause synthesis succeeds");
        assert_qwen3_chunks(&chunks, "normal synthesis");

        // Mid-synthesis cancellation interrupts slow generator and returns Cancelled.
        let turn2 = TurnId::new(2);
        cancel.set_active(turn2);
        let mut turn2_chunks = Vec::new();
        let res2 = worker.synthesize_clause(turn2, "SLOW_STREAM", &cancel, &mut |chunk| {
            turn2_chunks.push(chunk);
            assert!(cancel.cancel_turn(turn2), "barge-in cancels turn 2");
        });
        assert_eq!(
            res2,
            Err(PortError::Cancelled),
            "mid-synthesis cancellation returns PortError::Cancelled"
        );
        assert_eq!(
            turn2_chunks.len(),
            1,
            "aborted immediately after first yielded chunk"
        );

        // Subsequent turn drains any in-flight cancelled frames from turn 2 without leaking them.
        let turn3 = TurnId::new(3);
        cancel.set_active(turn3);
        let mut turn3_chunks = Vec::new();
        worker
            .synthesize_clause(turn3, "Fresh clause.", &cancel, &mut |chunk| {
                turn3_chunks.push(chunk);
            })
            .expect("turn 3 succeeds after draining turn 2 stale frames");
        assert_qwen3_chunks(&turn3_chunks, "turn 3 recovery");

        // Synthesis error surfaces worker error + stderr context.
        let turn4 = TurnId::new(4);
        cancel.set_active(turn4);
        let mut turn4_chunks = Vec::new();
        let err4 = worker.synthesize_clause(turn4, "TRIGGER_ERROR", &cancel, &mut |chunk| {
            turn4_chunks.push(chunk);
        });
        assert!(
            matches!(err4, Err(PortError::Failed(ref msg)) if msg.contains("simulated model error")),
            "worker error must surface diagnostic message, got {err4:?}"
        );

        // Restart replaces the running worker cleanly.
        worker.restart().expect("restart spawns fresh worker");
        assert!(worker.is_running(), "worker running after restart");

        worker.shutdown();
        assert!(!worker.is_running(), "worker stopped after shutdown");
    }

    #[test]
    fn stub_worker_crash_during_synthesis_reports_stderr_context() {
        let temp = TempDir::new("crash-stub");
        let stub_path = temp.path().join("crash_stub.py");
        let stub_py = r#"
import json
import struct
import sys

def send_event(obj):
    data = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(struct.pack("<BI", 0x02, len(data)))
    sys.stdout.buffer.write(data)
    sys.stdout.buffer.flush()

send_event({"event": "ready", "sample_rate_hz": 24000, "model": "stub"})
for line in sys.stdin:
    print("CRASH_STUB_STDERR_LINE", file=sys.stderr, flush=True)
    sys.exit(42)
"#;
        fs::write(&stub_path, stub_py).expect("write crash stub");

        let mut worker = MlxTtsWorker::spawn(MlxTtsConfig {
            program: "python3".to_owned(),
            program_args: Vec::new(),
            script_path: stub_path,
            startup_timeout: Duration::from_secs(5),
            synthesis_timeout: Duration::from_secs(5),
            shutdown_timeout: Duration::from_secs(1),
            ..MlxTtsConfig::default()
        })
        .expect("spawn crash stub");

        let turn = TurnId::new(5);
        let cancel = ActiveTurnCancel::with_active(turn);
        let err = worker.synthesize_clause(turn, "hello", &cancel, &mut |_| {});
        assert!(
            matches!(
                err,
                Err(PortError::Failed(ref msg)) if msg.contains("CRASH_STUB_STDERR_LINE")
            ),
            "crash error must include stderr context, got {err:?}"
        );
        assert!(
            !worker.is_running(),
            "crashed worker is marked stopped after teardown"
        );
    }

    #[test]
    fn drop_graceful_shutdown_and_unresponsive_kill_fallback_clean_up_without_hanging() {
        let temp = TempDir::new("drop-stubs");

        // 1. Graceful stub records the shutdown command on stdin and exits 0.
        let graceful_path = temp.path().join("graceful_stub.py");
        let marker_path = temp.path().join("graceful_saw_shutdown.txt");
        let graceful_py = format!(
            r#"
import json
import struct
import sys

def send_event(obj):
    data = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(struct.pack("<BI", 0x02, len(data)))
    sys.stdout.buffer.write(data)
    sys.stdout.buffer.flush()

send_event({{"event": "ready", "sample_rate_hz": 24000, "model": "stub"}})
for raw in sys.stdin:
    msg = json.loads(raw)
    if msg.get("cmd") == "shutdown":
        with open({:?}, "w", encoding="utf-8") as fh:
            fh.write("shutdown_ok")
        break
"#,
            marker_path.to_string_lossy().as_ref()
        );
        fs::write(&graceful_path, graceful_py).expect("write graceful stub");

        let graceful = MlxTtsWorker::spawn(MlxTtsConfig {
            program: "python3".to_owned(),
            program_args: Vec::new(),
            script_path: graceful_path,
            startup_timeout: Duration::from_secs(5),
            synthesis_timeout: Duration::from_secs(5),
            shutdown_timeout: Duration::from_secs(2),
            ..MlxTtsConfig::default()
        })
        .expect("spawn graceful stub");
        drop(graceful);

        let marker = fs::read_to_string(&marker_path).expect("graceful stub wrote marker");
        assert_eq!(marker, "shutdown_ok", "Drop sent shutdown command cleanly");

        // 2. Unresponsive stub ignores stdin/EOF; Drop must hit shutdown_timeout and kill + reap it.
        let stubborn_path = temp.path().join("stubborn_stub.py");
        let pid_path = temp.path().join("stubborn_pid.txt");
        let stubborn_py = format!(
            r#"
import json
import os
import struct
import sys
import time

with open({:?}, "w", encoding="utf-8") as fh:
    fh.write(str(os.getpid()))

data = json.dumps({{"event": "ready", "sample_rate_hz": 24000, "model": "stub"}}).encode("utf-8")
sys.stdout.buffer.write(struct.pack("<BI", 0x02, len(data)))
sys.stdout.buffer.write(data)
sys.stdout.buffer.flush()

while True:
    time.sleep(10)
"#,
            pid_path.to_string_lossy().as_ref()
        );
        fs::write(&stubborn_path, stubborn_py).expect("write stubborn stub");

        let stubborn = MlxTtsWorker::spawn(MlxTtsConfig {
            program: "python3".to_owned(),
            program_args: Vec::new(),
            script_path: stubborn_path,
            startup_timeout: Duration::from_secs(5),
            synthesis_timeout: Duration::from_secs(5),
            shutdown_timeout: Duration::from_millis(150),
            ..MlxTtsConfig::default()
        })
        .expect("spawn stubborn stub");

        let start = Instant::now();
        drop(stubborn);
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "Drop kill fallback must finish promptly after 150ms shutdown_timeout (took {elapsed:?})"
        );
    }

    #[test]
    fn python3_worker_qwen3_streaming_speaker_resolution_and_midstream_cancel() {
        let temp = TempDir::new("qwen3-mlx");
        write_fake_mlx_audio(temp.path());
        let call_log = temp.path().join("calls.jsonl");
        let cfg = python_worker_config_for_model(temp.path(), &call_log, "qwen3", None);

        let mut worker = MlxTtsWorker::spawn(cfg).expect("spawn Qwen3 worker");
        assert_eq!(worker.sample_rate_hz(), 24_000, "Qwen3 ready sample rate");

        let turn1 = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn1);
        let mut chunks = Vec::new();
        worker
            .synthesize_clause(turn1, "Hello Qwen.", &cancel, &mut |chunk| {
                chunks.push(chunk);
            })
            .expect("Qwen3 multi-chunk streaming succeeds");
        assert_eq!(chunks.len(), 2, "Qwen3 yields two streamed chunks");

        // Mid-stream cancellation between yielded chunks.
        let turn2 = TurnId::new(2);
        cancel.set_active(turn2);
        let mut turn2_chunks = Vec::new();
        let res2 = worker.synthesize_clause(turn2, "SLOW_STREAM", &cancel, &mut |chunk| {
            turn2_chunks.push(chunk);
            assert!(cancel.cancel_turn(turn2), "cancel turn 2 mid-stream");
        });
        assert_eq!(
            res2,
            Err(PortError::Cancelled),
            "Qwen3 mid-stream cancel returns Cancelled"
        );
        assert_eq!(
            turn2_chunks.len(),
            1,
            "Qwen3 stopped immediately after first chunk"
        );

        let turn3 = TurnId::new(3);
        cancel.set_active(turn3);
        let mut turn3_chunks = Vec::new();
        worker
            .synthesize_clause(turn3, "Recovered.", &cancel, &mut |chunk| {
                turn3_chunks.push(chunk);
            })
            .expect("Qwen3 recovers cleanly after cancel");
        assert_eq!(turn3_chunks.len(), 2, "turn 3 yields both Qwen3 chunks");
        worker.shutdown();

        let calls = read_fake_calls(&call_log);
        assert!(calls.len() >= 2, "recorded warmup and synth calls");
        let synth_call = calls
            .iter()
            .find(|c| c["text"] == "Hello Qwen.")
            .expect("find Hello Qwen call");
        assert_eq!(synth_call["kind"], "qwen3", "dispatched to Qwen3 stub");
        assert_eq!(
            synth_call["voice"], "Ryan",
            "case-insensitive speaker matched canonical 'Ryan'"
        );
        assert_eq!(
            synth_call["lang_code"], "English",
            "Qwen3 uses English lang_code"
        );
        assert_eq!(synth_call["stream"], true, "Qwen3 enables stream=True");
        assert_eq!(
            synth_call["streaming_interval"], 0.4,
            "Qwen3 receives streaming_interval=0.4"
        );
    }

    #[test]
    fn python3_worker_qwen3_speaker_and_lang_fallbacks() {
        let temp = TempDir::new("qwen3-fallback");
        write_fake_mlx_audio(temp.path());

        // 1. Unrecognized voice ("af_heart") and Kokoro lang_code ("a") fall back cleanly.
        let log_aiden = temp.path().join("calls_aiden.jsonl");
        let mut cfg_aiden = python_worker_config_for_model(
            temp.path(),
            &log_aiden,
            "mlx-community/Qwen3-TTS-fallback-aiden",
            Some("af_heart"),
        );
        cfg_aiden.lang_code = Some("a".to_owned());
        let mut w_aiden = MlxTtsWorker::spawn(cfg_aiden).expect("spawn Qwen3 aiden fallback");
        w_aiden.shutdown();
        let aiden_calls = read_fake_calls(&log_aiden);
        assert_eq!(
            aiden_calls[0]["voice"], "Aiden",
            "falls back to Aiden when Ryan is absent"
        );
        assert_eq!(
            aiden_calls[0]["lang_code"], "English",
            "Kokoro lang_code 'a' maps to English for Qwen3"
        );

        // 2. When none of (ryan, aiden, serena) exist, falls back to first supported speaker.
        let log_first = temp.path().join("calls_first.jsonl");
        let cfg_first = python_worker_config_for_model(
            temp.path(),
            &log_first,
            "mlx-community/Qwen3-TTS-fallback-first",
            None,
        );
        let mut w_first = MlxTtsWorker::spawn(cfg_first).expect("spawn Qwen3 first fallback");
        w_first.shutdown();
        let first_calls = read_fake_calls(&log_first);
        assert_eq!(
            first_calls[0]["voice"], "Vivian",
            "falls back to first supported speaker when preferred names absent"
        );
    }

    #[test]
    fn python3_worker_chatterbox_and_soprano_dispatch_and_streaming_interval_validation() {
        let temp = TempDir::new("chatterbox-soprano");
        write_fake_mlx_audio(temp.path());

        // 1. Chatterbox Turbo streams with stream=True, streaming_interval=0.4, no voice/lang_code.
        let cb_log = temp.path().join("cb_calls.jsonl");
        let cb_cfg = python_worker_config_for_model(temp.path(), &cb_log, "chatterbox", None);
        let mut cb_worker = MlxTtsWorker::spawn(cb_cfg).expect("spawn Chatterbox worker");
        let turn1 = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn1);
        let mut cb_chunks = Vec::new();
        cb_worker
            .synthesize_clause(turn1, "Chatterbox hello.", &cancel, &mut |chunk| {
                cb_chunks.push(chunk);
            })
            .expect("Chatterbox streams cleanly");
        assert_eq!(cb_chunks.len(), 2, "Chatterbox yields two streamed chunks");

        let turn2 = TurnId::new(2);
        cancel.set_active(turn2);
        let mut cancel_chunks = Vec::new();
        let cancel_res = cb_worker.synthesize_clause(turn2, "SLOW_STREAM", &cancel, &mut |chunk| {
            cancel_chunks.push(chunk);
            assert!(cancel.cancel_turn(turn2), "cancel Chatterbox mid-stream");
        });
        assert_eq!(
            cancel_res,
            Err(PortError::Cancelled),
            "Chatterbox mid-stream cancel returns Cancelled"
        );
        assert_eq!(
            cancel_chunks.len(),
            1,
            "Chatterbox stops after first chunk on cancel"
        );
        cb_worker.shutdown();

        let cb_calls = read_fake_calls(&cb_log);
        let cb_synth = cb_calls
            .iter()
            .find(|c| c["text"] == "Chatterbox hello.")
            .expect("find Chatterbox synth call");
        assert_eq!(cb_synth["stream"], true, "Chatterbox sets stream=True");
        assert_eq!(
            cb_synth["streaming_interval"], 0.4,
            "Chatterbox sets streaming_interval=0.4"
        );

        // 2. Soprano 1.1 omits voice/lang_code/speed/stream/streaming_interval and uses 32 kHz.
        let sop_log = temp.path().join("sop_calls.jsonl");
        let sop_cfg = python_worker_config_for_model(temp.path(), &sop_log, "soprano", None);
        let mut sop_worker = MlxTtsWorker::spawn(sop_cfg).expect("spawn Soprano worker");
        assert_eq!(
            sop_worker.sample_rate_hz(),
            32_000,
            "Soprano reports 32 kHz sample rate"
        );
        let mut sop_chunks = Vec::new();
        cancel.set_active(turn1);
        sop_worker
            .synthesize_clause(turn1, "Soprano hello.", &cancel, &mut |chunk| {
                sop_chunks.push(chunk);
            })
            .expect("Soprano synthesis succeeds");
        assert_eq!(sop_chunks.len(), 1, "Soprano yields one chunk");
        assert_eq!(
            sop_chunks[0].sample_rate_hz, 32_000,
            "Soprano chunk uses 32 kHz sample rate"
        );
        sop_worker.shutdown();

        let sop_calls = read_fake_calls(&sop_log);
        assert!(
            sop_calls
                .iter()
                .any(|c| c["kind"] == "soprano" && c["text"] == "Soprano hello."),
            "Soprano received clean generate(text=...) call without extra kwargs"
        );

        // 3. scripts/tts-worker.py rejects invalid --streaming-interval values.
        for bad in ["0", "-0.1", "nan", "inf"] {
            let output = Command::new("python3")
                .arg(repo_tts_worker_script())
                .args(["--streaming-interval", bad])
                .output()
                .expect("run python3 tts-worker.py with bad --streaming-interval");
            assert!(
                !output.status.success(),
                "--streaming-interval {bad} must exit non-zero"
            );
        }
    }

    #[test]
    fn python3_worker_explicit_kokoro_preset_end_to_end() {
        let temp = TempDir::new("kokoro-explicit");
        write_fake_mlx_audio(temp.path());
        let call_log = temp.path().join("kokoro_calls.jsonl");
        let cfg = python_worker_config_for_model(temp.path(), &call_log, "kokoro", None);

        let mut worker = MlxTtsWorker::spawn(cfg).expect("spawn explicit Kokoro worker");
        assert_eq!(
            worker.config().model,
            DEFAULT_KOKORO_MODEL,
            "explicit kokoro preset resolves to DEFAULT_KOKORO_MODEL"
        );
        assert_eq!(
            worker.sample_rate_hz(),
            DEFAULT_KOKORO_SAMPLE_RATE_HZ,
            "Kokoro ready handshake sets 24 kHz sample rate"
        );

        let turn1 = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn1);
        let mut chunks = Vec::new();
        worker
            .synthesize_clause(turn1, "Hello Kokoro.", &cancel, &mut |chunk| {
                chunks.push(chunk);
            })
            .expect("explicit Kokoro synthesis succeeds");
        assert_eq!(chunks.len(), 1, "Kokoro yields one PCM chunk");
        assert_eq!(
            chunks[0].sample_rate_hz, 24_000,
            "Kokoro chunk rate is 24 kHz"
        );
        assert_eq!(
            chunks[0].pcm,
            vec![0.25, -0.25, 0.5, -0.5],
            "PCM f32 samples match fake Kokoro output"
        );
        worker.shutdown();

        let calls = read_fake_calls(&call_log);
        let synth_call = calls
            .iter()
            .find(|c| c["text"] == "Hello Kokoro.")
            .expect("find Hello Kokoro call");
        assert_eq!(synth_call["kind"], "kokoro", "dispatched to Kokoro stub");
        assert_eq!(
            synth_call["model"], DEFAULT_KOKORO_MODEL,
            "call log records DEFAULT_KOKORO_MODEL"
        );
        assert_eq!(
            synth_call["voice"], DEFAULT_KOKORO_VOICE,
            "call log records DEFAULT_KOKORO_VOICE"
        );
        assert_eq!(
            synth_call["lang_code"], DEFAULT_KOKORO_LANG_CODE,
            "call log records DEFAULT_KOKORO_LANG_CODE"
        );
    }

    #[test]
    fn python3_tts_worker_parse_args_defaults_to_qwen3_and_accepts_kokoro_override() {
        let py_check = r#"
import importlib.util
import json
import sys

spec = importlib.util.spec_from_file_location("tts_worker", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
default_args = mod._parse_args([])
kokoro_args = mod._parse_args(["--model", "mlx-community/Kokoro-82M-bf16"])
print(json.dumps({"default_model": default_args.model, "kokoro_model": kokoro_args.model}))
"#;
        let output = Command::new("python3")
            .args(["-B", "-c", py_check])
            .arg(repo_tts_worker_script())
            .output()
            .expect("run python3 _parse_args check on scripts/tts-worker.py");
        assert!(
            output.status.success(),
            "python3 _parse_args check failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("parse _parse_args JSON output");
        assert_eq!(
            parsed["default_model"], DEFAULT_QWEN3_1_7B_MODEL,
            "tts-worker.py _parse_args([]) defaults --model to Qwen3 1.7B"
        );
        assert_eq!(
            parsed["kokoro_model"], DEFAULT_KOKORO_MODEL,
            "tts-worker.py _parse_args accepts explicit Kokoro --model override"
        );
    }

    #[test]
    fn python3_tts_worker_instruct_parse_args_and_capability_gated_kwargs() {
        let py_check = r#"
import importlib.util
import json
import sys

spec = importlib.util.spec_from_file_location("tts_worker", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

class QwenPosOrKwModel:
    def generate(self, text, voice=None, lang_code="Auto", instruct=None, stream=False, streaming_interval=2.0, **kwargs):
        pass

class QwenKwOnlyModel:
    def generate(self, text, *, instruct=None):
        pass

class KokoroLikeModel:
    def generate(self, text, voice="af_heart", speed=1.0, lang_code="a", **kwargs):
        pass

class ChatterboxLikeModel:
    def generate(self, text, stream=False, streaming_interval=2.0, **kwargs):
        pass

class KwargsOnlyModel:
    def generate(self, text, **kwargs):
        pass

default_args = mod._parse_args([])
passed_args = mod._parse_args(["--instruct", "  Speak calmly.  "])
blank_args = mod._parse_args(["--instruct", "   \t "])
empty_args = mod._parse_args(["--instruct", ""])

qwen = QwenPosOrKwModel()
qwen_kwonly = QwenKwOnlyModel()
kokoro = KokoroLikeModel()
chatterbox = ChatterboxLikeModel()
kwargs_only = KwargsOnlyModel()

print(json.dumps({
    "default_instruct": default_args.instruct,
    "passed_instruct": passed_args.instruct,
    "qwen_with_instruct": mod._build_generate_kwargs(qwen, passed_args, "hi"),
    "qwen_kwonly_with_instruct": mod._build_generate_kwargs(qwen_kwonly, passed_args, "hi"),
    "qwen_without_instruct": mod._build_generate_kwargs(qwen, default_args, "hi"),
    "qwen_blank_instruct": mod._build_generate_kwargs(qwen, blank_args, "hi"),
    "qwen_empty_instruct": mod._build_generate_kwargs(qwen, empty_args, "hi"),
    "kokoro_with_instruct": mod._build_generate_kwargs(kokoro, passed_args, "hi"),
    "chatterbox_with_instruct": mod._build_generate_kwargs(chatterbox, passed_args, "hi"),
    "kwargs_only_with_instruct": mod._build_generate_kwargs(kwargs_only, passed_args, "hi"),
}))
"#;
        let output = Command::new("python3")
            .args(["-B", "-c", py_check])
            .arg(repo_tts_worker_script())
            .output()
            .expect("run python3 _build_generate_kwargs instruct check");
        assert!(
            output.status.success(),
            "python3 instruct check failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let res: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("parse instruct check JSON");

        assert!(
            res["default_instruct"].is_null(),
            "_parse_args([]) defaults instruct to None"
        );
        assert_eq!(
            res["passed_instruct"], "  Speak calmly.  ",
            "_parse_args preserves passed --instruct string verbatim"
        );
        assert_eq!(
            res["qwen_with_instruct"]["instruct"], "Speak calmly.",
            "Qwen positional-or-keyword model receives stripped instruct"
        );
        assert_eq!(
            res["qwen_kwonly_with_instruct"]["instruct"], "Speak calmly.",
            "Qwen keyword-only model receives stripped instruct"
        );
        assert!(
            res["qwen_without_instruct"].get("instruct").is_none(),
            "instruct omitted when --instruct is None"
        );
        assert!(
            res["qwen_blank_instruct"].get("instruct").is_none(),
            "instruct omitted when --instruct is whitespace-only"
        );
        assert!(
            res["qwen_empty_instruct"].get("instruct").is_none(),
            "instruct omitted when --instruct is empty"
        );
        assert!(
            res["kokoro_with_instruct"].get("instruct").is_none(),
            "Kokoro-like signature with **kwargs omits instruct"
        );
        assert!(
            res["chatterbox_with_instruct"].get("instruct").is_none(),
            "Chatterbox-like signature with **kwargs omits instruct"
        );
        assert!(
            res["kwargs_only_with_instruct"].get("instruct").is_none(),
            "**kwargs-only signature omits instruct"
        );
    }

    #[test]
    fn python3_worker_instruct_forwarding_for_qwen3_and_omission_for_non_instruct_models() {
        let temp = TempDir::new("instruct-e2e");
        write_fake_mlx_audio(temp.path());

        // 1. Qwen3 with instruct forwards stripped instruct on both warmup and synth calls.
        let qwen_log = temp.path().join("qwen_instruct.jsonl");
        let mut qwen_cfg = python_worker_config_for_model(temp.path(), &qwen_log, "qwen3", None);
        qwen_cfg.instruct = Some("  Warm and conversational.  ".to_owned());
        let mut qwen_worker =
            MlxTtsWorker::spawn(qwen_cfg).expect("spawn Qwen3 worker with instruct");
        let turn1 = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn1);
        let mut qwen_chunks = Vec::new();
        qwen_worker
            .synthesize_clause(turn1, "Instructed hello.", &cancel, &mut |chunk| {
                qwen_chunks.push(chunk);
            })
            .expect("Qwen3 instructed synthesis succeeds");
        assert_eq!(qwen_chunks.len(), 2, "Qwen3 instructed run yields chunks");
        qwen_worker.shutdown();

        let qwen_calls = read_fake_calls(&qwen_log);
        let warmup_call = qwen_calls
            .iter()
            .find(|c| c["text"] == "Ready.")
            .expect("find Qwen3 warmup call");
        assert_eq!(
            warmup_call["instruct"], "Warm and conversational.",
            "warmup call forwards stripped instruct"
        );
        let synth_call = qwen_calls
            .iter()
            .find(|c| c["text"] == "Instructed hello.")
            .expect("find Qwen3 synth call");
        assert_eq!(
            synth_call["instruct"], "Warm and conversational.",
            "synth call forwards stripped instruct"
        );

        // 2. Qwen3 without instruct keeps instruct as None (JSON null).
        let qwen_none_log = temp.path().join("qwen_none.jsonl");
        let qwen_none_cfg =
            python_worker_config_for_model(temp.path(), &qwen_none_log, "qwen3", None);
        let mut qwen_none_worker =
            MlxTtsWorker::spawn(qwen_none_cfg).expect("spawn Qwen3 worker without instruct");
        let mut qwen_none_chunks = Vec::new();
        qwen_none_worker
            .synthesize_clause(turn1, "Plain hello.", &cancel, &mut |chunk| {
                qwen_none_chunks.push(chunk);
            })
            .expect("Qwen3 uninstructed synthesis succeeds");
        qwen_none_worker.shutdown();

        let qwen_none_calls = read_fake_calls(&qwen_none_log);
        let plain_call = qwen_none_calls
            .iter()
            .find(|c| c["text"] == "Plain hello.")
            .expect("find Qwen3 plain synth call");
        assert!(
            plain_call["instruct"].is_null(),
            "Qwen3 call omits instruct when unset (default None)"
        );

        // 3. Kokoro, Chatterbox, and Soprano all succeed even when instruct is configured,
        //    proving tts-worker.py does not pass instruct into their generate(**kwargs).
        for (model, text) in [
            ("kokoro", "Kokoro instructed."),
            ("chatterbox", "Chatterbox instructed."),
            ("soprano", "Soprano instructed."),
        ] {
            let log_path = temp.path().join(format!("{model}_instruct.jsonl"));
            let mut cfg = python_worker_config_for_model(temp.path(), &log_path, model, None);
            cfg.instruct = Some("Speak excitedly.".to_owned());
            let mut worker =
                MlxTtsWorker::spawn(cfg).expect("spawn non-instruct model with instruct");
            let mut chunks = Vec::new();
            worker
                .synthesize_clause(turn1, text, &cancel, &mut |chunk| {
                    chunks.push(chunk);
                })
                .expect("non-instruct model synthesis succeeds without unexpected instruct kwarg");
            assert!(
                !chunks.is_empty(),
                "{model} yields audio chunks when instruct is set"
            );
            worker.shutdown();
        }
    }

    #[cfg(unix)]
    mod resolve {
        use std::ffi::OsString;
        use std::os::unix::fs::PermissionsExt;
        use std::path::Path;

        use super::super::resolve_program;
        use voice_core::ports::PortError;

        fn make(dir: &Path, name: &str, mode: u32) {
            std::fs::create_dir_all(dir).expect("mkdir");
            let f = dir.join(name);
            std::fs::write(&f, b"#!/bin/sh\n").expect("write");
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(mode)).expect("chmod");
        }

        #[test]
        fn earlier_path_dir_wins() {
            let t = tempfile::tempdir().expect("tmp");
            let (a, b) = (t.path().join("a"), t.path().join("b"));
            let home = t.path().join("home");
            make(&a, "uv", 0o755);
            make(&b, "uv", 0o755);
            make(&home.join(".local/bin"), "uv", 0o755);
            let path = std::env::join_paths([&a, &b]).expect("join");
            let got = resolve_program("uv", Some(&path), Some(&home)).expect("resolve");
            assert_eq!(got, a.join("uv"));
        }

        #[test]
        fn falls_back_to_home_dirs() {
            let t = tempfile::tempdir().expect("tmp");
            let home = t.path().join("home");
            make(&home.join(".local/bin"), "uv", 0o755);
            let empty = t.path().join("empty");
            std::fs::create_dir_all(&empty).expect("mkdir");
            let got = resolve_program("uv", Some(empty.as_os_str()), Some(&home)).expect("ok");
            assert_eq!(got, home.join(".local/bin/uv"));
            let home2 = t.path().join("home2");
            make(&home2.join(".cargo/bin"), "uv", 0o755);
            let got2 = resolve_program("uv", None, Some(&home2)).expect("ok");
            assert_eq!(got2, home2.join(".cargo/bin/uv"));
        }

        #[test]
        fn skips_non_executable_and_directories() {
            let t = tempfile::tempdir().expect("tmp");
            let (a, b, c) = (t.path().join("a"), t.path().join("b"), t.path().join("c"));
            make(&a, "uv", 0o644);
            std::fs::create_dir_all(b.join("uv")).expect("mkdir");
            make(&c, "uv", 0o755);
            let path = std::env::join_paths([&a, &b, &c]).expect("join");
            let got = resolve_program("uv", Some(&path), None).expect("resolve");
            assert_eq!(got, c.join("uv"));
        }

        #[test]
        fn separator_program_is_unchanged() {
            let got = resolve_program("./bin/uv", Some(OsString::new().as_os_str()), None);
            assert_eq!(got.expect("ok"), Path::new("./bin/uv"));
            let got2 = resolve_program("/nonexistent/uv", None, None);
            assert_eq!(got2.expect("ok"), Path::new("/nonexistent/uv"));
        }

        #[test]
        fn failure_lists_searched_dirs() {
            let t = tempfile::tempdir().expect("tmp");
            let (a, b) = (t.path().join("a"), t.path().join("b"));
            let home = t.path().join("home");
            let path = std::env::join_paths([&a, &b]).expect("join");
            let err = resolve_program("zz-no-such-tool", Some(&path), Some(&home))
                .expect_err("must fail");
            let PortError::Unavailable(msg) = err else {
                panic!("wrong variant");
            };
            for needle in [
                "zz-no-such-tool",
                &a.display().to_string(),
                &b.display().to_string(),
                &home.join(".local/bin").display().to_string(),
            ] {
                assert!(msg.contains(needle), "{msg} missing {needle}");
            }
        }
    }
}
