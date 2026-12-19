//! Allowlisted Python script execution tool (`run_script`) with fail-closed path
//! canonicalization, scrubbed environments, bounded UTF-8-safe output capture,
//! wall-clock timeouts, and safe Unix process-group termination.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use async_trait::async_trait;
use harness::tool::{Tool, ToolCtx, ToolResult};
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};
use voice_core::ports::PortError;

/// Stable name [`RunScriptTool`] is registered and invoked under.
pub const RUN_SCRIPT_TOOL_NAME: &str = "run_script";

/// Default Python executable invoked directly without a shell.
pub const DEFAULT_PYTHON_BIN: &str = "python3";

/// Default wall-clock timeout applied when a caller omits `timeout_secs`.
pub const DEFAULT_SCRIPT_TIMEOUT: Duration = Duration::from_secs(30);

/// Default maximum allowed wall-clock timeout for any single script execution.
pub const MAX_SCRIPT_TIMEOUT: Duration = Duration::from_secs(120);

/// Default maximum total stdout + stderr bytes captured per script execution (64 KiB).
pub const DEFAULT_MAX_SCRIPT_OUTPUT_BYTES: usize = 64 * 1024;

const POLL_SLICE: Duration = Duration::from_millis(10);
const PIPE_DRAIN_GRACE: Duration = Duration::from_millis(200);
const PIPE_READ_CHUNK_BYTES: usize = 4096;

/// Configuration for [`RunScriptTool`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunScriptConfig {
    /// Directory containing allowlisted `.py` scripts. Canonicalized at startup.
    pub script_dir: PathBuf,
    /// Python executable invoked directly via `std::process::Command::new`.
    pub python_bin: String,
    /// Default timeout used when `timeout_secs` is omitted or `null`.
    pub default_timeout: Duration,
    /// Upper bound enforced on caller-supplied `timeout_secs`.
    pub max_timeout: Duration,
    /// Maximum combined stdout + stderr bytes retained before discarding excess output.
    pub max_output_bytes: usize,
}

impl Default for RunScriptConfig {
    fn default() -> Self {
        Self {
            script_dir: PathBuf::new(),
            python_bin: DEFAULT_PYTHON_BIN.to_owned(),
            default_timeout: DEFAULT_SCRIPT_TIMEOUT,
            max_timeout: MAX_SCRIPT_TIMEOUT,
            max_output_bytes: DEFAULT_MAX_SCRIPT_OUTPUT_BYTES,
        }
    }
}

impl RunScriptConfig {
    /// Creates a configuration targeting `script_dir` with default runtime limits.
    #[must_use]
    pub fn new(script_dir: impl Into<PathBuf>) -> Self {
        Self {
            script_dir: script_dir.into(),
            ..Self::default()
        }
    }

    /// Validates all fields and confirms `script_dir` exists and is a directory.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] when `script_dir` is empty, missing, or not a
    /// directory, when `python_bin` is empty or contains a NUL byte, when
    /// `default_timeout` or `max_timeout` is zero, when `default_timeout > max_timeout`,
    /// or when `max_output_bytes` is zero.
    pub fn validate(&self) -> Result<(), PortError> {
        let _canonical = self.validate_and_canonicalize()?;
        Ok(())
    }

    fn validate_and_canonicalize(&self) -> Result<PathBuf, PortError> {
        if self.script_dir.as_os_str().is_empty()
            || self
                .script_dir
                .to_str()
                .is_some_and(|s| s.trim().is_empty())
        {
            return Err(PortError::Failed(
                "RunScriptConfig script_dir must not be empty".to_owned(),
            ));
        }
        if self.python_bin.trim().is_empty() || self.python_bin.contains('\0') {
            return Err(PortError::Failed(
                "RunScriptConfig python_bin must be a non-empty executable name without NUL bytes"
                    .to_owned(),
            ));
        }
        if self.default_timeout.is_zero() {
            return Err(PortError::Failed(
                "RunScriptConfig default_timeout must be non-zero".to_owned(),
            ));
        }
        if self.max_timeout.is_zero() {
            return Err(PortError::Failed(
                "RunScriptConfig max_timeout must be non-zero".to_owned(),
            ));
        }
        if self.default_timeout > self.max_timeout {
            return Err(PortError::Failed(
                "RunScriptConfig default_timeout must not exceed max_timeout".to_owned(),
            ));
        }
        if self.max_output_bytes == 0 {
            return Err(PortError::Failed(
                "RunScriptConfig max_output_bytes must be non-zero".to_owned(),
            ));
        }

        let canonical_dir = fs::canonicalize(&self.script_dir).map_err(|err| {
            PortError::Failed(format!(
                "RunScriptConfig script_dir cannot be canonicalized ({:?})",
                err.kind()
            ))
        })?;
        let meta = fs::metadata(&canonical_dir).map_err(|err| {
            PortError::Failed(format!(
                "RunScriptConfig script_dir metadata unavailable ({:?})",
                err.kind()
            ))
        })?;
        if !meta.is_dir() {
            return Err(PortError::Failed(
                "RunScriptConfig script_dir must be a directory".to_owned(),
            ));
        }

        Ok(canonical_dir)
    }
}

/// Tool that executes allowlisted `.py` scripts directly via Python with no shell.
#[derive(Debug)]
pub struct RunScriptTool {
    canonical_script_dir: PathBuf,
    python_bin: String,
    default_timeout: Duration,
    max_timeout: Duration,
    max_output_bytes: usize,
    cancel_rx: watch::Receiver<bool>,
}

impl RunScriptTool {
    /// Validates `config`, canonicalizes `script_dir`, and wires cooperative cancellation.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if [`RunScriptConfig::validate`] fails.
    pub fn new(
        config: RunScriptConfig,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<Self, PortError> {
        let canonical_script_dir = config.validate_and_canonicalize()?;
        Ok(Self {
            canonical_script_dir,
            python_bin: config.python_bin,
            default_timeout: config.default_timeout,
            max_timeout: config.max_timeout,
            max_output_bytes: config.max_output_bytes,
            cancel_rx,
        })
    }

    /// Returns the canonicalized allowlisted script directory path.
    #[must_use]
    pub fn script_dir(&self) -> &Path {
        &self.canonical_script_dir
    }

    fn parse_params<'a>(&self, input: &'a Value) -> Result<RunScriptParams<'a>, String> {
        let Some(obj) = input.as_object() else {
            return Err("run_script: input must be a JSON object".to_owned());
        };

        let script = match obj.get("script") {
            Some(Value::String(s)) if !s.trim().is_empty() => {
                if s.contains('\0') {
                    return Err("run_script: `script` must not contain NUL bytes".to_owned());
                }
                s.as_str()
            }
            Some(Value::String(_)) => {
                return Err("run_script: `script` must not be empty".to_owned());
            }
            Some(_) => {
                return Err("run_script: `script` must be a non-empty string".to_owned());
            }
            None => {
                return Err("run_script: missing required string field `script`".to_owned());
            }
        };

        let args = match obj.get("args") {
            None => Vec::new(),
            Some(Value::Array(items)) => {
                let mut parsed = Vec::with_capacity(items.len());
                for item in items {
                    let Some(arg) = item.as_str() else {
                        return Err(
                            "run_script: every element of `args` must be a string".to_owned()
                        );
                    };
                    if arg.contains('\0') {
                        return Err(
                            "run_script: elements of `args` must not contain NUL bytes".to_owned()
                        );
                    }
                    parsed.push(arg);
                }
                parsed
            }
            Some(_) => {
                return Err("run_script: `args` must be an array of strings".to_owned());
            }
        };

        let timeout = match obj.get("timeout_secs") {
            None | Some(Value::Null) => self.default_timeout,
            Some(Value::Number(num)) => {
                let Some(raw) = num.as_u64() else {
                    return Err(
                        "run_script: `timeout_secs` must be a non-negative integer".to_owned()
                    );
                };
                clamp_timeout_secs(raw, self.max_timeout)
            }
            Some(_) => {
                return Err("run_script: `timeout_secs` must be a non-negative integer".to_owned());
            }
        };

        Ok(RunScriptParams {
            script,
            args,
            timeout,
        })
    }

    fn resolve_script_path(&self, script: &str) -> Result<PathBuf, String> {
        let req_path = Path::new(script);
        if req_path.is_absolute() {
            return Err(
                "run_script: `script` must be a relative path inside the allowlisted script directory"
                    .to_owned(),
            );
        }

        let mut has_normal = false;
        for component in req_path.components() {
            match component {
                Component::Normal(_) => has_normal = true,
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(format!(
                        "run_script: `{script}` must not contain parent or root path components"
                    ));
                }
            }
        }
        if !has_normal {
            return Err(format!(
                "run_script: `{script}` must refer to a `.py` file inside the allowlisted script directory"
            ));
        }
        if req_path.extension().and_then(OsStr::to_str) != Some("py") {
            return Err(format!(
                "run_script: `{script}` must have a `.py` extension"
            ));
        }

        let candidate = self.canonical_script_dir.join(req_path);
        let canonical_target = fs::canonicalize(&candidate)
            .map_err(|err| format!("run_script: cannot resolve `{script}` ({:?})", err.kind()))?;
        if !canonical_target.starts_with(&self.canonical_script_dir)
            || canonical_target == self.canonical_script_dir
        {
            return Err(format!(
                "run_script: `{script}` resolves outside the allowlisted script directory"
            ));
        }
        if canonical_target.extension().and_then(OsStr::to_str) != Some("py") {
            return Err(format!(
                "run_script: `{script}` target must be a `.py` file"
            ));
        }
        let meta = fs::metadata(&canonical_target)
            .map_err(|err| format!("run_script: cannot inspect `{script}` ({:?})", err.kind()))?;
        if !meta.is_file() {
            return Err(format!("run_script: `{script}` must be a regular file"));
        }

        Ok(canonical_target)
    }

    fn build_command(&self, canonical_target: &Path, args: &[&str]) -> Command {
        let path_env = std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
        let lang_env = std::env::var_os("LANG").unwrap_or_else(|| OsString::from("C"));

        let mut command = Command::new(&self.python_bin);
        let _: &mut Command = command
            .arg(canonical_target)
            .args(args)
            .current_dir(&self.canonical_script_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear()
            .env("PATH", path_env)
            .env("LANG", lang_env)
            .env("PYTHONUNBUFFERED", "1");

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let _: &mut Command = command.process_group(0);
        }

        command
    }

    fn finish_result(
        &self,
        script: &str,
        timeout: Duration,
        outcome: RunOutcome,
        capture: &OutputCapture,
        ctx: &ToolCtx,
    ) -> ToolResult {
        let detail = format_capture_detail(capture, self.max_output_bytes);
        let (is_error, summary) = match outcome {
            RunOutcome::Exited(status) if status.success() => {
                let suffix = if capture.truncated {
                    " (output truncated)"
                } else {
                    ""
                };
                (
                    false,
                    format!("run_script: `{script}` exited with status 0{suffix}"),
                )
            }
            RunOutcome::Exited(status) => (
                true,
                format!(
                    "run_script: `{script}` failed ({})",
                    format_exit_status(status)
                ),
            ),
            RunOutcome::TimedOut => (
                true,
                format!(
                    "run_script: `{script}` timed out after {}",
                    format_duration_brief(timeout)
                ),
            ),
            RunOutcome::Cancelled => (
                true,
                format!("run_script: `{script}` cancelled before completion"),
            ),
            RunOutcome::WaitError(err) => (
                true,
                format!(
                    "run_script: `{script}` failed while waiting for process ({:?})",
                    err.kind()
                ),
            ),
        };

        if detail.is_empty() {
            if is_error {
                ToolResult::error(summary)
            } else {
                ToolResult::ok(summary)
            }
        } else {
            let mut result = ToolResult::with_detail(summary, detail, ctx);
            result.is_error = is_error;
            result
        }
    }
}

#[async_trait]
impl Tool for RunScriptTool {
    fn name(&self) -> &str {
        RUN_SCRIPT_TOOL_NAME
    }

    fn schema(&self) -> Value {
        let default_secs = self.default_timeout.as_secs().max(1);
        let max_secs = self.max_timeout.as_secs().max(1);
        json!({
            "name": RUN_SCRIPT_TOOL_NAME,
            "description": concat!(
                "Execute an allowlisted Python (`.py`) script inside the configured script directory ",
                "directly via Python with no shell interpolation, a scrubbed environment, bounded ",
                "output capture, and a wall-clock timeout."
            ),
            "input_schema": {
                "type": "object",
                "properties": {
                    "script": {
                        "type": "string",
                        "description": "Relative path to an allowlisted `.py` script inside the configured script directory."
                    },
                    "args": {
                        "type": "array",
                        "items": {
                            "type": "string"
                        },
                        "description": "Optional command-line arguments passed verbatim to the script."
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "description": "Optional wall-clock timeout in seconds (clamped to 1..=max_timeout).",
                        "minimum": 1,
                        "maximum": max_secs,
                        "default": default_secs
                    }
                },
                "required": ["script"]
            }
        })
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolResult {
        let params = match self.parse_params(&input) {
            Ok(params) => params,
            Err(msg) => return ToolResult::error(msg),
        };
        let canonical_target = match self.resolve_script_path(params.script) {
            Ok(path) => path,
            Err(msg) => return ToolResult::error(msg),
        };

        let mut cancel_rx = self.cancel_rx.clone();
        if *cancel_rx.borrow_and_update() {
            return ToolResult::error(format!(
                "run_script: `{}` cancelled before execution",
                params.script
            ));
        }

        let mut command = self.build_command(&canonical_target, &params.args);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                return ToolResult::error(format!(
                    "run_script: failed to spawn `{}` ({:?})",
                    self.python_bin,
                    err.kind()
                ));
            }
        };

        let Some(stdout_pipe) = child.stdout.take() else {
            let mut guard = ProcessGroupGuard::new(child);
            guard.kill_group_and_reap();
            return ToolResult::error(format!(
                "run_script: stdout pipe unavailable for `{}`",
                params.script
            ));
        };
        let Some(stderr_pipe) = child.stderr.take() else {
            let mut guard = ProcessGroupGuard::new(child);
            guard.kill_group_and_reap();
            return ToolResult::error(format!(
                "run_script: stderr pipe unavailable for `{}`",
                params.script
            ));
        };

        let mut guard = ProcessGroupGuard::new(child);
        let capture = Arc::new(Mutex::new(OutputCapture::new(self.max_output_bytes)));

        let stdout_done_rx =
            spawn_pipe_reader(stdout_pipe, StreamKind::Stdout, Arc::clone(&capture));
        let stderr_done_rx =
            spawn_pipe_reader(stderr_pipe, StreamKind::Stderr, Arc::clone(&capture));

        let (outcome, pipe_state) = wait_for_child(
            &mut guard,
            &mut cancel_rx,
            params.timeout,
            stdout_done_rx,
            stderr_done_rx,
        )
        .await;

        drain_remaining_pipes(pipe_state).await;

        let captured = capture.lock().unwrap_or_else(PoisonError::into_inner);
        self.finish_result(params.script, params.timeout, outcome, &captured, ctx)
    }
}

struct RunScriptParams<'a> {
    script: &'a str,
    args: Vec<&'a str>,
    timeout: Duration,
}

enum RunOutcome {
    Exited(ExitStatus),
    TimedOut,
    Cancelled,
    WaitError(io::Error),
}

#[derive(Clone, Copy)]
enum StreamKind {
    Stdout,
    Stderr,
}

struct OutputCapture {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    remaining: usize,
    truncated: bool,
}

impl OutputCapture {
    fn new(max_output_bytes: usize) -> Self {
        Self {
            stdout: Vec::new(),
            stderr: Vec::new(),
            remaining: max_output_bytes,
            truncated: false,
        }
    }

    fn append(&mut self, stream: StreamKind, chunk: &[u8]) {
        if self.remaining == 0 {
            if !chunk.is_empty() {
                self.truncated = true;
            }
            return;
        }
        let take = chunk.len().min(self.remaining);
        let Some(slice) = chunk.get(..take) else {
            return;
        };
        match stream {
            StreamKind::Stdout => self.stdout.extend_from_slice(slice),
            StreamKind::Stderr => self.stderr.extend_from_slice(slice),
        }
        self.remaining = self.remaining.saturating_sub(take);
        if take < chunk.len() {
            self.truncated = true;
        }
    }
}

struct ProcessGroupGuard {
    child: Child,
    reaped: bool,
}

impl ProcessGroupGuard {
    const fn new(child: Child) -> Self {
        Self {
            child,
            reaped: false,
        }
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.reaped {
            return Ok(None);
        }
        match self.child.try_wait() {
            Ok(Some(status)) => {
                self.reaped = true;
                Ok(Some(status))
            }
            Ok(None) => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn kill_group_and_reap(&mut self) {
        if self.reaped {
            return;
        }
        // Snapshot the child PID (equal to its PGID under process_group(0)) before
        // reaping so the kernel cannot recycle the PGID before the group signal lands.
        let pgid = self.child.id();
        #[cfg(unix)]
        kill_process_group(pgid);
        #[cfg(not(unix))]
        let _: u32 = pgid;
        drop(self.child.kill());
        drop(self.child.wait());
        self.reaped = true;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_group_and_reap();
    }
}

#[cfg(unix)]
fn kill_process_group(pgid: u32) {
    if pgid <= 1 {
        return;
    }
    let target = format!("-{pgid}");
    let args = ["-s", "KILL", "--", target.as_str()];
    let status = Command::new("/bin/kill")
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if status.is_err() {
        drop(
            Command::new("kill")
                .args(args)
                .env_clear()
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status(),
        );
    }
}

struct PipeDrainState {
    stdout_done: bool,
    stdout_done_rx: oneshot::Receiver<()>,
    stderr_done: bool,
    stderr_done_rx: oneshot::Receiver<()>,
}

fn spawn_pipe_reader<R: Read + Send + 'static>(
    mut reader: R,
    stream: StreamKind,
    capture: Arc<Mutex<OutputCapture>>,
) -> oneshot::Receiver<()> {
    let (done_tx, done_rx) = oneshot::channel();
    drop(thread::spawn(move || {
        let mut buf = [0u8; PIPE_READ_CHUNK_BYTES];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if let Some(chunk) = buf.get(..n) {
                        let mut guard = capture.lock().unwrap_or_else(PoisonError::into_inner);
                        guard.append(stream, chunk);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _sent: bool = done_tx.send(()).is_ok();
    }));
    done_rx
}

async fn drain_remaining_pipes(mut state: PipeDrainState) {
    if state.stdout_done && state.stderr_done {
        return;
    }
    let drain = async {
        if !state.stdout_done {
            let _ok: bool = (&mut state.stdout_done_rx).await.is_ok();
        }
        if !state.stderr_done {
            let _ok: bool = (&mut state.stderr_done_rx).await.is_ok();
        }
    };
    drop(tokio::time::timeout(PIPE_DRAIN_GRACE, drain).await);
}

async fn wait_for_child(
    guard: &mut ProcessGroupGuard,
    cancel_rx: &mut watch::Receiver<bool>,
    timeout: Duration,
    mut stdout_done_rx: oneshot::Receiver<()>,
    mut stderr_done_rx: oneshot::Receiver<()>,
) -> (RunOutcome, PipeDrainState) {
    let timeout_sleep = tokio::time::sleep(timeout);
    tokio::pin!(timeout_sleep);
    let mut cancel_open = true;
    let mut stdout_done = false;
    let mut stderr_done = false;

    let outcome = loop {
        let pipes_done = stdout_done && stderr_done;
        // Defer reaping the leader until both pipes reach EOF so an exited parent
        // keeps its PGID pinned while any same-group grandchild still holds pipes open.
        if pipes_done {
            match guard.try_wait() {
                Ok(Some(status)) => break RunOutcome::Exited(status),
                Ok(None) => {}
                Err(err) => {
                    guard.kill_group_and_reap();
                    break RunOutcome::WaitError(err);
                }
            }
        }
        if *cancel_rx.borrow_and_update() {
            guard.kill_group_and_reap();
            break RunOutcome::Cancelled;
        }

        tokio::select! {
            biased;
            changed = cancel_rx.changed(), if cancel_open => {
                match changed {
                    Ok(()) => {
                        if *cancel_rx.borrow_and_update() {
                            guard.kill_group_and_reap();
                            break RunOutcome::Cancelled;
                        }
                    }
                    Err(_) => {
                        cancel_open = false;
                    }
                }
            }
            () = &mut timeout_sleep => {
                if stdout_done && stderr_done {
                    match guard.try_wait() {
                        Ok(Some(status)) => break RunOutcome::Exited(status),
                        Ok(None) => {
                            guard.kill_group_and_reap();
                            break RunOutcome::TimedOut;
                        }
                        Err(err) => {
                            guard.kill_group_and_reap();
                            break RunOutcome::WaitError(err);
                        }
                    }
                }
                guard.kill_group_and_reap();
                break RunOutcome::TimedOut;
            }
            res = &mut stdout_done_rx, if !stdout_done => {
                let _ok: bool = res.is_ok();
                stdout_done = true;
            }
            res = &mut stderr_done_rx, if !stderr_done => {
                let _ok: bool = res.is_ok();
                stderr_done = true;
            }
            () = tokio::time::sleep(POLL_SLICE), if pipes_done => {}
        }
    };

    (
        outcome,
        PipeDrainState {
            stdout_done,
            stdout_done_rx,
            stderr_done,
            stderr_done_rx,
        },
    )
}

fn clamp_timeout_secs(raw_secs: u64, max_timeout: Duration) -> Duration {
    Duration::from_secs(raw_secs.max(1)).min(max_timeout)
}

fn format_exit_status(status: ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("exit status {code}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("terminated by signal {signal}");
        }
    }
    "non-zero exit status".to_owned()
}

fn format_duration_brief(duration: Duration) -> String {
    if duration.subsec_nanos() == 0 {
        format!("{}s", duration.as_secs())
    } else {
        format!("{}ms", duration.as_millis())
    }
}

fn trim_incomplete_utf8_tail(bytes: &[u8]) -> usize {
    let mut start = bytes.len();
    let mut back = 0usize;
    while start > 0 && back < 3 {
        let prev = start.saturating_sub(1);
        let Some(&byte) = bytes.get(prev) else {
            break;
        };
        if (byte & 0xC0) == 0x80 {
            start = prev;
            back = back.saturating_add(1);
        } else {
            break;
        }
    }
    if start > 0 {
        let lead_idx = start.saturating_sub(1);
        if let Some(&lead) = bytes.get(lead_idx)
            && lead >= 0xC0
        {
            start = lead_idx;
        }
    }
    match std::str::from_utf8(bytes.get(start..).unwrap_or_default()) {
        Err(err) if err.error_len().is_none() => start,
        Ok(_) | Err(_) => bytes.len(),
    }
}

fn decode_captured_utf8(bytes: &[u8], truncated: bool) -> String {
    let slice = if truncated {
        let end = trim_incomplete_utf8_tail(bytes);
        bytes.get(..end).unwrap_or(bytes)
    } else {
        bytes
    };
    String::from_utf8_lossy(slice).into_owned()
}

fn format_capture_detail(capture: &OutputCapture, max_output_bytes: usize) -> String {
    let stdout = decode_captured_utf8(&capture.stdout, capture.truncated);
    let stderr = decode_captured_utf8(&capture.stderr, capture.truncated);
    let mut detail = String::new();

    if !stdout.is_empty() {
        detail.push_str(&stdout);
    }
    if !stderr.is_empty() {
        if !detail.is_empty() && !detail.ends_with('\n') {
            detail.push('\n');
        }
        detail.push_str("stderr:\n");
        detail.push_str(&stderr);
    }
    if capture.truncated {
        if !detail.is_empty() && !detail.ends_with('\n') {
            detail.push('\n');
        }
        detail.push_str("[output truncated at ");
        detail.push_str(&max_output_bytes.to_string());
        detail.push_str(" bytes]");
    }

    detail
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use harness::tool::{StubOffloadSink, Tool, ToolCtx};
    use harness::workspace::Workspace;
    use serde_json::json;
    use tempfile::TempDir;
    use tokio::sync::watch;

    use super::{
        DEFAULT_MAX_SCRIPT_OUTPUT_BYTES, DEFAULT_PYTHON_BIN, DEFAULT_SCRIPT_TIMEOUT,
        MAX_SCRIPT_TIMEOUT, RUN_SCRIPT_TOOL_NAME, RunScriptConfig, RunScriptTool,
        clamp_timeout_secs,
    };

    struct TestEnv {
        _dir: TempDir,
        root: PathBuf,
        ctx: ToolCtx,
    }

    fn test_env() -> TestEnv {
        let dir = tempfile::tempdir().expect("create script tempdir");
        let root = dir.path().canonicalize().expect("canonicalize tempdir");
        let ws = Workspace::new(&root, None).expect("construct workspace");
        let ctx = ToolCtx::new(Arc::new(ws), Arc::new(StubOffloadSink));
        TestEnv {
            _dir: dir,
            root,
            ctx,
        }
    }

    fn write_script(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create script parent dir");
        }
        fs::write(path, body).expect("write script");
    }

    #[test]
    fn config_defaults_validate_and_tool_new_fail_closed() {
        let defaults = RunScriptConfig::default();
        assert_eq!(
            defaults.python_bin, DEFAULT_PYTHON_BIN,
            "default python_bin"
        );
        assert_eq!(
            defaults.default_timeout, DEFAULT_SCRIPT_TIMEOUT,
            "default timeout is 30s"
        );
        assert_eq!(
            defaults.max_timeout, MAX_SCRIPT_TIMEOUT,
            "max timeout is 120s"
        );
        assert_eq!(
            defaults.max_output_bytes, DEFAULT_MAX_SCRIPT_OUTPUT_BYTES,
            "max output is 64 KiB"
        );

        let env = test_env();
        let file_path = env.root.join("not_a_dir.py");
        fs::write(&file_path, "print('hi')\n").expect("create regular file");
        let missing = env.root.join("does_not_exist");

        let invalid_configs = vec![
            RunScriptConfig::default(),
            RunScriptConfig::new("   "),
            RunScriptConfig::new(&missing),
            RunScriptConfig::new(&file_path),
            RunScriptConfig {
                python_bin: "   ".to_owned(),
                ..RunScriptConfig::new(&env.root)
            },
            RunScriptConfig {
                python_bin: "python3\0bad".to_owned(),
                ..RunScriptConfig::new(&env.root)
            },
            RunScriptConfig {
                default_timeout: Duration::ZERO,
                ..RunScriptConfig::new(&env.root)
            },
            RunScriptConfig {
                max_timeout: Duration::ZERO,
                ..RunScriptConfig::new(&env.root)
            },
            RunScriptConfig {
                default_timeout: Duration::from_secs(10),
                max_timeout: Duration::from_secs(5),
                ..RunScriptConfig::new(&env.root)
            },
            RunScriptConfig {
                max_output_bytes: 0,
                ..RunScriptConfig::new(&env.root)
            },
        ];

        for (idx, cfg) in invalid_configs.into_iter().enumerate() {
            assert!(
                cfg.validate().is_err(),
                "invalid config case {idx} must fail validate()"
            );
            let (_tx, rx) = watch::channel(false);
            assert!(
                RunScriptTool::new(cfg, rx).is_err(),
                "invalid config case {idx} must fail RunScriptTool::new()"
            );
        }

        #[cfg(unix)]
        {
            let link_parent = tempfile::tempdir().expect("create symlink parent");
            let link_path = link_parent.path().join("scripts-link");
            std::os::unix::fs::symlink(&env.root, &link_path).expect("symlink script dir");
            let cfg = RunScriptConfig::new(&link_path);
            assert!(cfg.validate().is_ok(), "symlinked directory validates");
            let (_tx, rx) = watch::channel(false);
            let tool = RunScriptTool::new(cfg, rx).expect("construct tool with symlinked dir");
            assert_eq!(
                tool.script_dir(),
                env.root.as_path(),
                "startup canonicalizes script_dir"
            );
        }
    }

    #[test]
    fn name_schema_and_timeout_clamping_match_contract() {
        let env = test_env();
        let (_tx, rx) = watch::channel(false);
        let tool = RunScriptTool::new(RunScriptConfig::new(&env.root), rx).expect("build tool");

        assert_eq!(tool.name(), RUN_SCRIPT_TOOL_NAME, "tool name matches");
        assert_eq!(RUN_SCRIPT_TOOL_NAME, "run_script", "constant value matches");

        let schema = tool.schema();
        assert_eq!(schema["name"], json!("run_script"), "schema name matches");
        assert_eq!(
            schema["input_schema"]["required"],
            json!(["script"]),
            "script is required"
        );
        assert_eq!(
            schema["input_schema"]["properties"]["script"]["type"],
            json!("string"),
            "script type is string"
        );
        assert_eq!(
            schema["input_schema"]["properties"]["args"]["type"],
            json!("array"),
            "args type is array"
        );
        assert_eq!(
            schema["input_schema"]["properties"]["args"]["items"]["type"],
            json!("string"),
            "args items type is string"
        );
        assert_eq!(
            schema["input_schema"]["properties"]["timeout_secs"]["type"],
            json!("integer"),
            "timeout_secs type is integer"
        );

        assert_eq!(
            clamp_timeout_secs(0, MAX_SCRIPT_TIMEOUT),
            Duration::from_secs(1),
            "timeout_secs=0 clamps to 1s"
        );
        assert_eq!(
            clamp_timeout_secs(5, MAX_SCRIPT_TIMEOUT),
            Duration::from_secs(5),
            "timeout_secs=5 passes through"
        );
        assert_eq!(
            clamp_timeout_secs(999, MAX_SCRIPT_TIMEOUT),
            MAX_SCRIPT_TIMEOUT,
            "timeout_secs=999 clamps to max_timeout"
        );
    }

    #[tokio::test]
    async fn executes_valid_script_with_verbatim_args_and_canonical_cwd() {
        let env = test_env();
        write_script(
            &env.root,
            "sub/echo.py",
            "import json, os, sys\nprint(json.dumps({'cwd': os.getcwd(), 'args': sys.argv[1:]}))\n",
        );

        let (_tx, rx) = watch::channel(false);
        let tool = RunScriptTool::new(RunScriptConfig::new(&env.root), rx).expect("build tool");
        let raw_args = ["; echo pwned", "$(id)", "$HOME", "with spaces"];
        let res = tool
            .run(json!({"script": "sub/echo.py", "args": raw_args}), &env.ctx)
            .await;

        assert!(!res.is_error, "valid script succeeds: {}", res.summary);
        let detail = res.detail.expect("expected stdout detail");
        let parsed: serde_json::Value = serde_json::from_str(&detail).expect("valid JSON stdout");
        assert_eq!(
            parsed["cwd"],
            json!(env.root.to_string_lossy()),
            "cwd is canonical script_dir"
        );
        assert_eq!(
            parsed["args"],
            json!(raw_args),
            "args delivered verbatim without shell interpolation"
        );
    }

    #[tokio::test]
    async fn reports_nonzero_exit_and_spawn_errors_without_leaking_root() {
        let env = test_env();
        write_script(
            &env.root,
            "fail.py",
            "import sys\nprint('out line')\nprint('err line', file=sys.stderr)\nsys.exit(7)\n",
        );
        let root_str = env.root.to_string_lossy().into_owned();

        let (_tx, rx) = watch::channel(false);
        let tool = RunScriptTool::new(RunScriptConfig::new(&env.root), rx).expect("build tool");
        let res = tool.run(json!({"script": "fail.py"}), &env.ctx).await;

        assert!(res.is_error, "non-zero exit sets is_error");
        assert!(
            res.summary.contains("exit status 7"),
            "summary reports exit code 7: {}",
            res.summary
        );
        let detail = res.detail.expect("captured output detail");
        assert!(detail.contains("out line"), "captures stdout: {detail}");
        assert!(detail.contains("err line"), "captures stderr: {detail}");

        let (_tx2, rx2) = watch::channel(false);
        let missing_bin_cfg = RunScriptConfig {
            python_bin: "nonexistent-python-bin-for-voice-engine-test".to_owned(),
            ..RunScriptConfig::new(&env.root)
        };
        let bad_tool = RunScriptTool::new(missing_bin_cfg, rx2).expect("build tool");
        let spawn_res = bad_tool.run(json!({"script": "fail.py"}), &env.ctx).await;
        assert!(spawn_res.is_error, "missing python_bin sets is_error");
        assert!(
            !spawn_res.summary.contains(&root_str),
            "spawn error must not leak host script_dir: {}",
            spawn_res.summary
        );
    }

    #[tokio::test]
    async fn rejects_invalid_inputs_traversal_non_py_and_escapes_without_path_leak() {
        let env = test_env();
        let outside = tempfile::tempdir().expect("create outside tempdir");
        write_script(outside.path(), "outside.py", "print('escape')\n");
        write_script(&env.root, "good.py", "print('ok')\n");
        write_script(&env.root, "notes.txt", "hello\n");
        fs::create_dir_all(env.root.join("dir.py")).expect("create dir named .py");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path().join("outside.py"), env.root.join("esc.py"))
                .expect("create escaping file symlink");
            std::os::unix::fs::symlink(outside.path(), env.root.join("esc_dir"))
                .expect("create escaping dir symlink");
            std::os::unix::fs::symlink(env.root.join("notes.txt"), env.root.join("sneaky.py"))
                .expect("create non-py target symlink");
        }

        let (_tx, rx) = watch::channel(false);
        let tool = RunScriptTool::new(RunScriptConfig::new(&env.root), rx).expect("build tool");
        let root_str = env.root.to_string_lossy().into_owned();
        let abs_good = env.root.join("good.py").to_string_lossy().into_owned();

        let mut cases = vec![
            json!(null),
            json!([]),
            json!("good.py"),
            json!({}),
            json!({"script": ""}),
            json!({"script": "   "}),
            json!({"script": 42}),
            json!({"script": "good\0.py"}),
            json!({"script": "good.py", "args": null}),
            json!({"script": "good.py", "args": "not-array"}),
            json!({"script": "good.py", "args": [123]}),
            json!({"script": "good.py", "args": ["ok\0bad"]}),
            json!({"script": "good.py", "timeout_secs": -1}),
            json!({"script": "good.py", "timeout_secs": 1.5}),
            json!({"script": "good.py", "timeout_secs": "5"}),
            json!({"script": "missing.py"}),
            json!({"script": "notes.txt"}),
            json!({"script": "/etc/passwd"}),
            json!({"script": abs_good}),
            json!({"script": "../outside.py"}),
            json!({"script": "sub/../../outside.py"}),
            json!({"script": "dir.py"}),
            json!({"script": "."}),
        ];
        #[cfg(unix)]
        {
            cases.push(json!({"script": "esc.py"}));
            cases.push(json!({"script": "esc_dir/outside.py"}));
            cases.push(json!({"script": "sneaky.py"}));
        }

        for input in cases {
            let res = tool.run(input.clone(), &env.ctx).await;
            assert!(
                res.is_error,
                "invalid input {input} must fail: {}",
                res.summary
            );
            assert!(
                !res.summary.contains(&root_str),
                "summary leaked host script_dir for {input}: {}",
                res.summary
            );
            let detail = res.detail.unwrap_or_default();
            assert!(
                !detail.contains(&root_str),
                "detail leaked host script_dir for {input}: {detail}"
            );
        }

        let marker = env.root.join("null_args_ran.marker");
        write_script(
            &env.root,
            "touch_marker.py",
            "from pathlib import Path\nimport sys\nPath(sys.argv[1] if len(sys.argv) > 1 else 'null_args_ran.marker').write_text('ran')\n",
        );
        let null_args_res = tool
            .run(json!({"script": "touch_marker.py", "args": null}), &env.ctx)
            .await;
        assert!(
            null_args_res.is_error,
            "explicit args: null must be rejected"
        );
        assert!(
            !marker.exists(),
            "explicit args: null must fail before spawning the script"
        );
    }

    #[tokio::test]
    async fn env_clear_strips_non_allowlisted_parent_env_vars() {
        let env = test_env();
        write_script(
            &env.root,
            "env_dump.py",
            "import json, os\nprint(json.dumps(dict(os.environ)))\n",
        );

        let allowed: HashSet<String> = ["PATH", "LANG", "PYTHONUNBUFFERED"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let parent_non_allowlisted: Vec<String> = std::env::vars_os()
            .filter_map(|(k, _)| {
                let key = k.into_string().ok()?;
                (!allowed.contains(&key)).then_some(key)
            })
            .collect();
        assert!(
            parent_non_allowlisted
                .iter()
                .any(|k| k == "CARGO_MANIFEST_DIR"),
            "expected CARGO_MANIFEST_DIR in parent test env"
        );

        let (_tx, rx) = watch::channel(false);
        let tool = RunScriptTool::new(RunScriptConfig::new(&env.root), rx).expect("build tool");
        let res = tool.run(json!({"script": "env_dump.py"}), &env.ctx).await;
        assert!(!res.is_error, "env dump script succeeds: {}", res.summary);

        let detail = res.detail.expect("env dump JSON detail");
        let child_env: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&detail).expect("valid JSON env map");

        assert_eq!(
            child_env.get("PYTHONUNBUFFERED"),
            Some(&json!("1")),
            "PYTHONUNBUFFERED=1 is set"
        );
        assert!(child_env.contains_key("PATH"), "PATH is preserved");
        assert!(child_env.contains_key("LANG"), "LANG is preserved");
        for key in parent_non_allowlisted {
            // CoreFoundation in the spawned macOS Python sets this key itself
            // after env_clear (it ignores any inherited value), so it is not a leak.
            if cfg!(target_os = "macos") && key == "__CF_USER_TEXT_ENCODING" {
                continue;
            }
            assert!(
                !child_env.contains_key(&key),
                "non-allowlisted parent env var `{key}` leaked into script"
            );
        }
    }

    #[tokio::test]
    async fn truncates_multibyte_utf8_and_drains_large_stdout_and_stderr_without_deadlock() {
        let env = test_env();
        write_script(
            &env.root,
            "utf8_big.py",
            "import sys\nsys.stdout.buffer.write(('é' * 50 + '🚀' * 50).encode('utf-8'))\n",
        );

        let (_tx, rx) = watch::channel(false);
        let small_cfg = RunScriptConfig {
            max_output_bytes: 15,
            ..RunScriptConfig::new(&env.root)
        };
        let small_tool = RunScriptTool::new(small_cfg, rx).expect("build small tool");
        let res = small_tool
            .run(json!({"script": "utf8_big.py"}), &env.ctx)
            .await;
        assert!(!res.is_error, "truncated script still exits 0");
        assert!(
            res.summary.contains("output truncated"),
            "summary notes truncation: {}",
            res.summary
        );
        let detail = res.detail.expect("truncated UTF-8 detail");
        assert!(
            detail.contains("[output truncated at 15 bytes]"),
            "detail includes truncation notice: {detail}"
        );
        assert!(
            !detail.contains('\u{FFFD}'),
            "split multi-byte UTF-8 sequence must not emit replacement char: {detail}"
        );

        write_script(
            &env.root,
            "flood.py",
            "import sys\nchunk = b'A' * 131072\nsys.stdout.buffer.write(chunk)\nsys.stderr.buffer.write(b'B' * 131072)\nsys.stdout.flush()\nsys.stderr.flush()\n",
        );
        let (_tx2, rx2) = watch::channel(false);
        let flood_cfg = RunScriptConfig {
            max_output_bytes: 1024,
            default_timeout: Duration::from_secs(5),
            max_timeout: Duration::from_secs(10),
            ..RunScriptConfig::new(&env.root)
        };
        let flood_tool = RunScriptTool::new(flood_cfg, rx2).expect("build flood tool");
        let flood_res = flood_tool
            .run(json!({"script": "flood.py"}), &env.ctx)
            .await;
        assert!(
            !flood_res.is_error,
            "large stdout/stderr flood must drain without deadlock: {}",
            flood_res.summary
        );
        let flood_detail = flood_res.detail.expect("flood truncation detail");
        assert!(
            flood_detail.contains("[output truncated at 1024 bytes]"),
            "flood detail reports 1024-byte cap"
        );
    }

    #[tokio::test]
    async fn enforces_wall_clock_timeout_and_clamps_timeout_secs() {
        let env = test_env();
        write_script(&env.root, "sleep.py", "import time\ntime.sleep(30)\n");

        let (_tx, rx) = watch::channel(false);
        let cfg = RunScriptConfig {
            default_timeout: Duration::from_millis(250),
            max_timeout: Duration::from_millis(400),
            ..RunScriptConfig::new(&env.root)
        };
        let tool = RunScriptTool::new(cfg, rx).expect("build tool");

        let start = Instant::now();
        let res = tool.run(json!({"script": "sleep.py"}), &env.ctx).await;
        let elapsed = start.elapsed();
        assert!(res.is_error, "timed out script sets is_error");
        assert!(
            res.summary.contains("timed out"),
            "summary mentions timeout: {}",
            res.summary
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "default timeout stopped script promptly: {elapsed:?}"
        );

        let start_clamped = Instant::now();
        let clamped = tool
            .run(json!({"script": "sleep.py", "timeout_secs": 999}), &env.ctx)
            .await;
        let elapsed_clamped = start_clamped.elapsed();
        assert!(clamped.is_error, "clamped timeout sets is_error");
        assert!(
            clamped.summary.contains("timed out"),
            "clamped summary mentions timeout: {}",
            clamped.summary
        );
        assert!(
            elapsed_clamped < Duration::from_secs(5),
            "caller timeout_secs=999 clamped to max_timeout: {elapsed_clamped:?}"
        );
    }

    #[cfg(unix)]
    fn is_pid_alive(pid: u32) -> bool {
        std::process::Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[cfg(unix)]
    async fn wait_for_pid_file(path: &Path) -> u32 {
        let start = Instant::now();
        loop {
            if let Ok(text) = fs::read_to_string(path)
                && let Ok(pid) = text.trim().parse::<u32>()
                && is_pid_alive(pid)
            {
                return pid;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "timed out waiting for live PID in {}",
                path.display()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    async fn wait_for_pid_dead(pid: u32, label: &str) {
        let start = Instant::now();
        while is_pid_alive(pid) {
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "{label} PID {pid} survived process-group kill"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    async fn wait_for_pid_zombie(pid: u32) {
        let start = Instant::now();
        loop {
            if let Ok(output) = std::process::Command::new("ps")
                .args(["-o", "state=", "-p", &pid.to_string()])
                .output()
                && output.status.success()
            {
                let state = String::from_utf8_lossy(&output.stdout);
                if state.trim_start().starts_with('Z') {
                    return;
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "timed out waiting for parent PID {pid} to exit into zombie state"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    fn write_parent_exit_grandchild_script(root: &Path) {
        write_script(
            root,
            "spawn_and_exit.py",
            r"import os, subprocess, sys
gc_file, ch_file = sys.argv[1], sys.argv[2]
def write_atomic(path, val):
    tmp = path + '.tmp'
    with open(tmp, 'w', encoding='utf-8') as f:
        f.write(str(val))
    os.replace(tmp, path)
gc = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'])
write_atomic(gc_file, gc.pid)
write_atomic(ch_file, os.getpid())
print('parent-exiting', flush=True)
sys.exit(0)
",
        );
    }

    #[cfg(unix)]
    fn write_grandchild_script(root: &Path) {
        write_script(
            root,
            "spawn_tree.py",
            r"import os, subprocess, sys, time
gc_file, ch_file = sys.argv[1], sys.argv[2]
def write_atomic(path, val):
    tmp = path + '.tmp'
    with open(tmp, 'w', encoding='utf-8') as f:
        f.write(str(val))
    os.replace(tmp, path)
gc = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'])
write_atomic(gc_file, gc.pid)
write_atomic(ch_file, os.getpid())
time.sleep(30)
",
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_precancel_skips_execution() {
        let env = test_env();
        write_grandchild_script(&env.root);

        let (pre_tx, pre_rx) = watch::channel(true);
        let pre_tool = RunScriptTool::new(RunScriptConfig::new(&env.root), pre_rx).expect("tool");
        let pre_gc = env.root.join("pre_gc.pid");
        let pre_ch = env.root.join("pre_ch.pid");
        let pre_res = pre_tool
            .run(
                json!({
                    "script": "spawn_tree.py",
                    "args": [pre_gc.to_string_lossy(), pre_ch.to_string_lossy()]
                }),
                &env.ctx,
            )
            .await;
        assert!(pre_res.is_error, "pre-cancelled run returns error");
        assert!(
            pre_res.summary.contains("cancelled"),
            "pre-cancelled summary mentions cancellation: {}",
            pre_res.summary
        );
        assert!(!pre_ch.exists(), "pre-cancelled run never spawned script");
        drop(pre_tx);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_cancel_kills_process_group_and_grandchild() {
        let env = test_env();
        write_grandchild_script(&env.root);

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let cancel_tool =
            RunScriptTool::new(RunScriptConfig::new(&env.root), cancel_rx).expect("tool");
        let gc_path = env.root.join("cancel_gc.pid");
        let ch_path = env.root.join("cancel_ch.pid");
        let cancel_fut = cancel_tool.run(
            json!({
                "script": "spawn_tree.py",
                "args": [gc_path.to_string_lossy(), ch_path.to_string_lossy()]
            }),
            &env.ctx,
        );
        let (ch_pid, gc_pid, cancel_res) = {
            tokio::pin!(cancel_fut);
            let mut ch_pid = 0u32;
            let mut gc_pid = 0u32;
            let mut sent_cancel = false;
            loop {
                tokio::select! {
                    biased;
                    res = &mut cancel_fut => {
                        break (ch_pid, gc_pid, res);
                    }
                    () = tokio::time::sleep(Duration::from_millis(20)), if !sent_cancel => {
                        if let Ok(gc_text) = fs::read_to_string(&gc_path)
                            && let Ok(ch_text) = fs::read_to_string(&ch_path)
                            && let (Ok(gc), Ok(ch)) = (gc_text.trim().parse::<u32>(), ch_text.trim().parse::<u32>())
                            && is_pid_alive(gc)
                            && is_pid_alive(ch)
                        {
                            gc_pid = gc;
                            ch_pid = ch;
                            cancel_tx.send(true).expect("send cancel");
                            sent_cancel = true;
                        }
                    }
                }
            }
        };
        assert!(
            ch_pid > 1 && gc_pid > 1,
            "observed live child and grandchild"
        );
        assert!(cancel_res.is_error, "cancelled run sets is_error");
        assert!(
            cancel_res.summary.contains("cancelled"),
            "cancelled summary mentions cancellation: {}",
            cancel_res.summary
        );
        wait_for_pid_dead(ch_pid, "cancelled child").await;
        wait_for_pid_dead(gc_pid, "cancelled grandchild").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_drop_kills_process_group_and_grandchild() {
        let env = test_env();
        write_grandchild_script(&env.root);

        let (_drop_tx, drop_rx) = watch::channel(false);
        let drop_tool = RunScriptTool::new(RunScriptConfig::new(&env.root), drop_rx).expect("tool");
        let drop_gc_path = env.root.join("drop_gc.pid");
        let drop_ch_path = env.root.join("drop_ch.pid");
        let (drop_ch_pid, drop_gc_pid) = {
            let run_fut = drop_tool.run(
                json!({
                    "script": "spawn_tree.py",
                    "args": [drop_gc_path.to_string_lossy(), drop_ch_path.to_string_lossy()]
                }),
                &env.ctx,
            );
            tokio::select! {
                res = run_fut => {
                    panic!("expected run_fut to stay running until dropped, got: {}", res.summary);
                }
                pids = async {
                    let gc = wait_for_pid_file(&drop_gc_path).await;
                    let ch = wait_for_pid_file(&drop_ch_path).await;
                    (ch, gc)
                } => pids,
            }
        };
        wait_for_pid_dead(drop_ch_pid, "dropped child").await;
        wait_for_pid_dead(drop_gc_pid, "dropped grandchild").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_timeout_kills_process_group_and_grandchild() {
        let env = test_env();
        write_grandchild_script(&env.root);

        let (_to_tx, to_rx) = watch::channel(false);
        let to_cfg = RunScriptConfig {
            default_timeout: Duration::from_secs(1),
            max_timeout: Duration::from_secs(2),
            ..RunScriptConfig::new(&env.root)
        };
        let to_tool = RunScriptTool::new(to_cfg, to_rx).expect("tool");
        let to_gc_path = env.root.join("timeout_gc.pid");
        let to_ch_path = env.root.join("timeout_ch.pid");
        let to_res = to_tool
            .run(
                json!({
                    "script": "spawn_tree.py",
                    "args": [to_gc_path.to_string_lossy(), to_ch_path.to_string_lossy()]
                }),
                &env.ctx,
            )
            .await;
        assert!(to_res.is_error, "timeout sets is_error");
        assert!(
            to_res.summary.contains("timed out"),
            "timeout summary mentions timeout: {}",
            to_res.summary
        );
        let to_ch_pid: u32 = fs::read_to_string(&to_ch_path)
            .expect("read timeout child pid")
            .trim()
            .parse()
            .expect("parse timeout child pid");
        let to_gc_pid: u32 = fs::read_to_string(&to_gc_path)
            .expect("read timeout grandchild pid")
            .trim()
            .parse()
            .expect("parse timeout grandchild pid");
        wait_for_pid_dead(to_ch_pid, "timed-out child").await;
        wait_for_pid_dead(to_gc_pid, "timed-out grandchild").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_parent_exit_with_grandchild_holding_pipes_enforces_timeout() {
        let env = test_env();
        write_parent_exit_grandchild_script(&env.root);

        let (_tx, rx) = watch::channel(false);
        let cfg = RunScriptConfig {
            default_timeout: Duration::from_millis(400),
            max_timeout: Duration::from_secs(2),
            ..RunScriptConfig::new(&env.root)
        };
        let tool = RunScriptTool::new(cfg, rx).expect("tool");
        let gc_path = env.root.join("exit_timeout_gc.pid");
        let ch_path = env.root.join("exit_timeout_ch.pid");

        let start = Instant::now();
        let res = tool
            .run(
                json!({
                    "script": "spawn_and_exit.py",
                    "args": [gc_path.to_string_lossy(), ch_path.to_string_lossy()]
                }),
                &env.ctx,
            )
            .await;
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_secs(5),
            "timeout must not block waiting on grandchild holding pipes: {elapsed:?}"
        );
        assert!(
            res.is_error,
            "early parent exit with grandchild holding pipes must time out: {}",
            res.summary
        );
        assert!(
            res.summary.contains("timed out"),
            "summary must report timeout: {}",
            res.summary
        );
        let gc_pid: u32 = fs::read_to_string(&gc_path)
            .expect("read grandchild pid")
            .trim()
            .parse()
            .expect("parse grandchild pid");
        let ch_pid: u32 = fs::read_to_string(&ch_path)
            .expect("read child pid")
            .trim()
            .parse()
            .expect("parse child pid");
        wait_for_pid_dead(ch_pid, "early-exit timed-out parent").await;
        wait_for_pid_dead(gc_pid, "early-exit timed-out grandchild").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_parent_exit_with_grandchild_holding_pipes_honors_cancel() {
        let env = test_env();
        write_parent_exit_grandchild_script(&env.root);

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let cfg = RunScriptConfig {
            default_timeout: Duration::from_secs(30),
            max_timeout: Duration::from_secs(30),
            ..RunScriptConfig::new(&env.root)
        };
        let tool = RunScriptTool::new(cfg, cancel_rx).expect("tool");
        let gc_path = env.root.join("exit_cancel_gc.pid");
        let ch_path = env.root.join("exit_cancel_ch.pid");

        let start = Instant::now();
        let run_fut = tool.run(
            json!({
                "script": "spawn_and_exit.py",
                "args": [gc_path.to_string_lossy(), ch_path.to_string_lossy()]
            }),
            &env.ctx,
        );
        let (ch_pid, gc_pid, res) = {
            tokio::pin!(run_fut);
            let mut ch_pid = 0u32;
            let mut gc_pid = 0u32;
            let mut sent_cancel = false;
            let wait_zombie = async {
                let gc = wait_for_pid_file(&gc_path).await;
                let ch = wait_for_pid_file(&ch_path).await;
                wait_for_pid_zombie(ch).await;
                (ch, gc)
            };
            tokio::pin!(wait_zombie);
            loop {
                tokio::select! {
                    biased;
                    res = &mut run_fut => break (ch_pid, gc_pid, res),
                    (ch, gc) = &mut wait_zombie, if !sent_cancel => {
                        ch_pid = ch;
                        gc_pid = gc;
                        cancel_tx.send(true).expect("send cancel");
                        sent_cancel = true;
                    }
                }
            }
        };
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "cancellation must complete promptly after parent exits: {:?}",
            start.elapsed()
        );
        assert!(
            ch_pid > 1 && gc_pid > 1,
            "observed zombie parent and live grandchild"
        );
        assert!(res.is_error, "cancelled run sets is_error");
        assert!(
            res.summary.contains("cancelled"),
            "summary mentions cancellation: {}",
            res.summary
        );
        wait_for_pid_dead(ch_pid, "early-exit cancelled parent").await;
        wait_for_pid_dead(gc_pid, "early-exit cancelled grandchild").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_parent_exit_with_grandchild_holding_pipes_kills_on_drop() {
        let env = test_env();
        write_parent_exit_grandchild_script(&env.root);

        let (_tx, rx) = watch::channel(false);
        let cfg = RunScriptConfig {
            default_timeout: Duration::from_secs(30),
            max_timeout: Duration::from_secs(30),
            ..RunScriptConfig::new(&env.root)
        };
        let tool = RunScriptTool::new(cfg, rx).expect("tool");
        let gc_path = env.root.join("exit_drop_gc.pid");
        let ch_path = env.root.join("exit_drop_ch.pid");

        let (ch_pid, gc_pid) = {
            let run_fut = tool.run(
                json!({
                    "script": "spawn_and_exit.py",
                    "args": [gc_path.to_string_lossy(), ch_path.to_string_lossy()]
                }),
                &env.ctx,
            );
            tokio::select! {
                res = run_fut => {
                    panic!("expected run_fut to stay pending while grandchild holds pipes, got: {}", res.summary);
                }
                pids = async {
                    let gc = wait_for_pid_file(&gc_path).await;
                    let ch = wait_for_pid_file(&ch_path).await;
                    wait_for_pid_zombie(ch).await;
                    (ch, gc)
                } => pids,
            }
        };
        wait_for_pid_dead(ch_pid, "early-exit dropped parent").await;
        wait_for_pid_dead(gc_pid, "early-exit dropped grandchild").await;
    }
}
