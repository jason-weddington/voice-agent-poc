//! Managed long-lived `mlx-audio` Kokoro-82M subprocess adapter implementing [`TtsEngine`].

use std::collections::VecDeque;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use voice_core::TurnId;
use voice_core::ports::{AudioChunk, CancelCheck, PortError, TtsEngine};

use super::{WorkerCommand, WorkerEvent, WorkerFrame, read_frame, write_command};

/// Default HuggingFace/MLX model identifier for Phase 1 Kokoro TTS.
pub const DEFAULT_KOKORO_MODEL: &str = "mlx-community/Kokoro-82M-bf16";

/// Default Kokoro voice preset identifier.
pub const DEFAULT_KOKORO_VOICE: &str = "af_heart";

/// Default Kokoro language code (`"a"` = American English).
pub const DEFAULT_KOKORO_LANG_CODE: &str = "a";

/// Default Kokoro synthesis speed multiplier.
pub const DEFAULT_KOKORO_SPEED: f32 = 1.0;

/// Default Kokoro output PCM sample rate in hertz.
pub const DEFAULT_KOKORO_SAMPLE_RATE_HZ: u32 = 24_000;

/// Default launcher executable used to run `scripts/tts-worker.py` with PEP 723 dependencies.
pub const DEFAULT_WORKER_PROGRAM: &str = "uv";

/// Default relative path to the Python Kokoro TTS worker script.
pub const DEFAULT_WORKER_SCRIPT: &str = "scripts/tts-worker.py";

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
    /// MLX Kokoro model identifier passed via `--model`.
    pub model: String,
    /// Kokoro voice preset passed via `--voice`.
    pub voice: String,
    /// Kokoro language code passed via `--lang-code`.
    pub lang_code: String,
    /// Speech rate multiplier passed via `--speed`. Must be finite and positive.
    pub speed: f32,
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
            model: DEFAULT_KOKORO_MODEL.to_owned(),
            voice: DEFAULT_KOKORO_VOICE.to_owned(),
            lang_code: DEFAULT_KOKORO_LANG_CODE.to_owned(),
            speed: DEFAULT_KOKORO_SPEED,
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
            synthesis_timeout: DEFAULT_SYNTHESIS_TIMEOUT,
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
            max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
        }
    }
}

impl MlxTtsConfig {
    /// Validates executable, script path, model parameters, timeouts, and buffer bounds.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if any string parameter is empty, `speed` is non-finite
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
        if self.voice.trim().is_empty() {
            return Err(PortError::Failed(
                "MlxTtsConfig voice must not be empty".to_owned(),
            ));
        }
        if self.lang_code.trim().is_empty() {
            return Err(PortError::Failed(
                "MlxTtsConfig lang_code must not be empty".to_owned(),
            ));
        }
        if !self.speed.is_finite() || self.speed <= 0.0 {
            return Err(PortError::Failed(
                "MlxTtsConfig speed must be finite and greater than zero".to_owned(),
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

impl RunningWorker {
    fn start(config: &MlxTtsConfig) -> Result<Self, PortError> {
        let mut command = Command::new(&config.program);
        let _: &mut Command = command
            .args(&config.program_args)
            .arg(&config.script_path)
            .args([
                "--model",
                &config.model,
                "--voice",
                &config.voice,
                "--lang-code",
                &config.lang_code,
            ])
            .arg("--speed")
            .arg(config.speed.to_string())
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

/// Managed long-lived local `mlx-audio` Kokoro-82M TTS worker implementing [`TtsEngine`].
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

    fn write_fake_mlx_audio(root: &std::path::Path) {
        let utils_dir = root.join("mlx_audio").join("tts");
        fs::create_dir_all(&utils_dir).expect("create fake mlx_audio package dir");
        fs::write(root.join("mlx_audio").join("__init__.py"), "").expect("write init");
        fs::write(utils_dir.join("__init__.py"), "").expect("write tts init");

        let utils_py = r#"
import os
import sys
import time

# Deliberately noisy stdout at import time (both Python print and raw FD 1 write)
# to verify scripts/tts-worker.py redirects FD 1 to stderr before importing.
print("FAKE_MLX_IMPORT_PRINT_STDOUT", flush=True)
os.write(1, b"FAKE_MLX_IMPORT_RAW_FD1\n")

class FakeResult:
    def __init__(self, audio, sample_rate):
        self.audio = audio
        self.sample_rate = sample_rate

class FakeKokoroModel:
    def __init__(self, model_name):
        self.model_name = model_name

    def generate(self, text, voice="af_heart", speed=1.0, lang_code="a"):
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

def load_model(model_name):
    print(f"FAKE_MLX_LOAD_MODEL {model_name}", flush=True)
    return FakeKokoroModel(model_name)
"#;
        fs::write(utils_dir.join("utils.py"), utils_py).expect("write fake utils.py");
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
        assert_eq!(cfg.model, DEFAULT_KOKORO_MODEL, "default model");
        assert_eq!(cfg.voice, DEFAULT_KOKORO_VOICE, "default voice");
        assert_eq!(cfg.lang_code, DEFAULT_KOKORO_LANG_CODE, "default lang_code");
        assert!(
            (cfg.speed - DEFAULT_KOKORO_SPEED).abs() < f32::EPSILON,
            "default speed"
        );
        assert!(cfg.validate().is_ok(), "default MlxTtsConfig validates");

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
                voice: String::new(),
                ..MlxTtsConfig::default()
            },
            MlxTtsConfig {
                lang_code: String::new(),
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
            DEFAULT_KOKORO_MODEL,
            "config getter exposes model"
        );

        // FD-1 isolation: noisy import prints/writes must appear in stderr, not corrupt stdout frames.
        let stderr_boot = worker.stderr_snapshot();
        assert!(
            stderr_boot.contains("FAKE_MLX_IMPORT_PRINT_STDOUT")
                && stderr_boot.contains("FAKE_MLX_IMPORT_RAW_FD1")
                && stderr_boot.contains("FAKE_MLX_LOAD_MODEL"),
            "FD-1 output from mlx_audio must be redirected to stderr: {stderr_boot}"
        );

        // Empty clause short-circuits cleanly.
        let turn1 = TurnId::new(1);
        let cancel = ActiveTurnCancel::with_active(turn1);
        let mut chunks = Vec::new();
        worker
            .synthesize_clause(turn1, "   ", &cancel, &mut |chunk| chunks.push(chunk))
            .expect("whitespace clause is a no-op");
        assert!(chunks.is_empty(), "whitespace clause emits no audio");

        // Normal synthesis yields 24 kHz f32 PCM samples.
        worker
            .synthesize_clause(turn1, "Hello world.", &cancel, &mut |chunk| {
                chunks.push(chunk);
            })
            .expect("normal clause synthesis succeeds");
        assert_eq!(chunks.len(), 1, "one PCM chunk yielded");
        assert_eq!(chunks[0].sample_rate_hz, 24_000, "chunk rate is 24 kHz");
        assert_eq!(
            chunks[0].pcm,
            vec![0.25, -0.25, 0.5, -0.5],
            "PCM f32 samples match fake Kokoro output"
        );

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
        assert_eq!(turn3_chunks.len(), 1, "turn 3 receives its own PCM chunk");
        assert_eq!(
            turn3_chunks[0].pcm,
            vec![0.25, -0.25, 0.5, -0.5],
            "turn 3 audio matches fresh clause"
        );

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
}
