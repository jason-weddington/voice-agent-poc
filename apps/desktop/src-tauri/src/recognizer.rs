//! Speech recognition first use: the download size, the download itself and its cancellation.
//!
//! `voice-engine` chooses the recognizer, checks its files and downloads them. This module only
//! holds the current attempt's cancel flag and presents progress as whole percentages.

use std::cell::Cell;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::Serialize;
use tauri::ipc::Channel;
use tauri::{AppHandle, Manager, State};
use voice_core::Language;
use voice_core::ports::PortError;
use voice_engine::{CliArgs, InstallOutcome};

/// How long app exit waits for a cancelled download to remove its partial file.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

/// How an attempt that did not fail ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum DownloadResult {
    /// The recognizer is installed and verified.
    Installed,
    /// The attempt was cancelled.
    Cancelled,
}

#[derive(Default)]
struct Attempts {
    /// The newest attempt's cancel flag, until that attempt ends.
    current: Option<Arc<AtomicBool>>,
    /// Attempts begun and not yet ended, including cancelled ones still winding down.
    running: usize,
}

#[derive(Default)]
struct Shared {
    attempts: Mutex<Attempts>,
    ended: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Attempts> {
        self.attempts.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Managed state for recognizer downloads.
#[derive(Clone, Default)]
pub(crate) struct RecognizerDownloads(Arc<Shared>);

/// One download attempt, registered from [`RecognizerDownloads::begin`] until it is dropped.
pub(crate) struct Attempt {
    shared: Arc<Shared>,
    cancel: Arc<AtomicBool>,
}

impl RecognizerDownloads {
    /// Registers a new attempt, cancelling any earlier one that could no longer be stopped.
    pub(crate) fn begin(&self) -> Attempt {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut attempts = self.0.lock();
        if let Some(previous) = attempts.current.replace(Arc::clone(&cancel)) {
            previous.store(true, Ordering::Release);
        }
        attempts.running = attempts.running.saturating_add(1);
        Attempt {
            shared: Arc::clone(&self.0),
            cancel,
        }
    }

    /// Cancels the newest attempt, if one is running.
    pub(crate) fn cancel(&self) {
        if let Some(cancel) = &self.0.lock().current {
            cancel.store(true, Ordering::Release);
        }
    }

    /// Cancels and waits a bounded time for every attempt to end.
    pub(crate) fn shutdown(&self) {
        self.shutdown_within(SHUTDOWN_WAIT);
    }

    fn shutdown_within(&self, wait: Duration) {
        self.cancel();
        let attempts = self.0.lock();
        drop(
            self.0
                .ended
                .wait_timeout_while(attempts, wait, |attempts| attempts.running > 0),
        );
    }
}

impl Attempt {
    /// Runs `download`, which fetches `total` bytes, reporting whole percentages to `on_percent`.
    pub(crate) fn run(
        self,
        total: u64,
        download: impl FnOnce(&Arc<AtomicBool>, &dyn Fn(u64)) -> Result<InstallOutcome, PortError>,
        on_percent: &dyn Fn(u8),
    ) -> Result<DownloadResult, PortError> {
        let last = Cell::new(None);
        let report = |percent: u8| {
            if last.replace(Some(percent)) != Some(percent) {
                on_percent(percent);
            }
        };
        report(0);
        let outcome = download(&self.cancel, &|received| {
            report(percent_of(received, total));
        });
        match outcome {
            Ok(InstallOutcome::Downloaded | InstallOutcome::AlreadyVerified) => {
                report(100);
                Ok(DownloadResult::Installed)
            }
            Err(PortError::Cancelled) => Ok(DownloadResult::Cancelled),
            Err(err) => Err(err),
        }
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        let mut attempts = self.shared.lock();
        if attempts
            .current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &self.cancel))
        {
            attempts.current = None;
        }
        attempts.running = attempts.running.saturating_sub(1);
        self.shared.ended.notify_all();
    }
}

fn percent_of(received: u64, total: u64) -> u8 {
    let percent = u128::from(received)
        .saturating_mul(100)
        .checked_div(u128::from(total))
        .unwrap_or(0);
    u8::try_from(percent.min(100)).unwrap_or(100)
}

fn parse_language(name: &str) -> Result<Language, String> {
    name.parse::<Language>().map_err(|err| err.to_string())
}

fn parse_second_language(name: Option<&str>) -> Result<Option<Language>, String> {
    name.map(parse_language).transpose()
}

/// Bytes still to download before `language`, and `second_language` if given, can be recognized,
/// or `None` when installed.
#[tauri::command]
pub(crate) async fn recognizer_download_size(
    language: String,
    second_language: Option<String>,
) -> Result<Option<u64>, String> {
    let language = parse_language(&language)?;
    let second_language = parse_second_language(second_language.as_deref())?;
    tauri::async_runtime::spawn_blocking(move || {
        voice_engine::recognizer_download_size(
            &CliArgs::default().model_dir,
            language,
            second_language,
        )
    })
    .await
    .map_err(|err| err.to_string())
}

fn model_mirror_url(value: Option<&str>) -> Option<&str> {
    value.filter(|url| !url.is_empty())
}

/// Downloads the recognizer for `language`, and `second_language` if given, sending whole percentages to `on_progress`.
#[tauri::command]
pub(crate) async fn download_recognizer(
    app: AppHandle,
    language: String,
    second_language: Option<String>,
    on_progress: Channel<u8>,
) -> Result<DownloadResult, String> {
    let language = parse_language(&language)?;
    let second_language = parse_second_language(second_language.as_deref())?;
    let attempt = app.state::<RecognizerDownloads>().begin();
    tauri::async_runtime::spawn_blocking(move || {
        let model_dir = CliArgs::default().model_dir;
        let total = voice_engine::recognizer_for(language, second_language)
            .source()
            .bytes;
        attempt
            .run(
                total,
                |cancel, progress| {
                    voice_engine::download_recognizer(
                        &model_dir,
                        language,
                        second_language,
                        model_mirror_url(option_env!("VOICE_AGENT_MODEL_MIRROR_URL")),
                        cancel,
                        progress,
                    )
                },
                &|percent| drop(on_progress.send(percent)),
            )
            .map_err(|err| {
                drop(writeln!(
                    std::io::stderr(),
                    "warning: speech recognition download failed: {err}"
                ));
                err.to_string()
            })
    })
    .await
    .map_err(|err| err.to_string())?
}

/// Cancels the running recognizer download, if any.
#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri command handler signature requires State parameter by value"
)]
pub(crate) fn cancel_recognizer_download(downloads: State<'_, RecognizerDownloads>) {
    downloads.cancel();
}

#[derive(Default)]
pub(crate) struct AlignerDownloads(pub(crate) RecognizerDownloads);

#[tauri::command]
pub(crate) async fn aligner_download_size() -> Result<Option<u64>, String> {
    tauri::async_runtime::spawn_blocking(|| {
        voice_engine::aligner_download_size(&CliArgs::default().model_dir)
    })
    .await
    .map_err(|err| err.to_string())
}

#[tauri::command]
pub(crate) async fn download_aligner(
    app: AppHandle,
    bytes: u64,
    on_progress: Channel<u8>,
) -> Result<DownloadResult, String> {
    let attempt = app.state::<AlignerDownloads>().0.begin();
    tauri::async_runtime::spawn_blocking(move || {
        let model_dir = CliArgs::default().model_dir;
        attempt
            .run(
                bytes,
                |cancel, progress| {
                    voice_engine::download_aligner(
                        &model_dir,
                        model_mirror_url(option_env!("VOICE_AGENT_MODEL_MIRROR_URL")),
                        cancel,
                        progress,
                    )
                },
                &|percent| drop(on_progress.send(percent)),
            )
            .map_err(|err| err.to_string())
    })
    .await
    .map_err(|err| err.to_string())?
}

#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri command handler signature requires State parameter by value"
)]
pub(crate) fn cancel_aligner_download(downloads: State<'_, AlignerDownloads>) {
    downloads.0.cancel();
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::mpsc;
    use std::time::Instant;

    use super::*;

    #[test]
    fn mirror_url_treats_unset_and_empty_as_disabled() {
        assert_eq!(model_mirror_url(None), None);
        assert_eq!(model_mirror_url(Some("")), None);
        assert_eq!(
            model_mirror_url(Some("https://example.test/models")),
            Some("https://example.test/models")
        );
    }

    #[test]
    fn the_second_language_is_optional_and_an_unknown_name_is_refused() {
        assert_eq!(parse_second_language(None), Ok(None));
        assert_eq!(
            parse_second_language(Some("Japanese")),
            Ok(Some(Language::Japanese))
        );
        assert!(parse_second_language(Some("Klingon")).is_err());
    }

    #[test]
    fn an_attempt_reports_whole_percentages_from_0_to_100() {
        let seen = RefCell::new(Vec::new());
        let result = RecognizerDownloads::default().begin().run(
            1_000,
            |_, progress| {
                for received in [1, 9, 10, 15, 500, 505, 999, 1_000] {
                    progress(received);
                }
                Ok(InstallOutcome::Downloaded)
            },
            &|percent| seen.borrow_mut().push(percent),
        );
        assert_eq!(result.expect("run"), DownloadResult::Installed);
        assert_eq!(seen.into_inner(), [0, 1, 50, 99, 100]);
    }

    #[test]
    fn an_already_verified_file_still_reports_100() {
        let seen = RefCell::new(Vec::new());
        let result = RecognizerDownloads::default().begin().run(
            1_000,
            |_, _| Ok(InstallOutcome::AlreadyVerified),
            &|percent| seen.borrow_mut().push(percent),
        );
        assert_eq!(result.expect("run"), DownloadResult::Installed);
        assert_eq!(seen.into_inner(), [0, 100]);
    }

    #[test]
    fn cancelling_returns_cancelled_rather_than_an_error() {
        let downloads = RecognizerDownloads::default();
        let attempt = downloads.begin();
        let result = attempt.run(
            10,
            |cancel, _| {
                downloads.cancel();
                assert!(cancel.load(Ordering::Acquire), "the flag is set");
                Err(PortError::Cancelled)
            },
            &|_| {},
        );
        assert_eq!(result.expect("not an error"), DownloadResult::Cancelled);
    }

    #[test]
    fn a_failed_download_returns_an_error() {
        let result = RecognizerDownloads::default().begin().run(
            10,
            |_, _| Err(PortError::Failed("no network".to_owned())),
            &|_| {},
        );
        assert!(matches!(result, Err(PortError::Failed(_))), "{result:?}");
    }

    #[test]
    fn a_late_cancelled_attempt_leaves_the_newer_one_cancellable() {
        let downloads = RecognizerDownloads::default();
        let older = downloads.begin();
        downloads.cancel();
        let newer = downloads.begin();
        let newer_flag = Arc::clone(&newer.cancel);
        let result = older.run(10, |_, _| Err(PortError::Cancelled), &|_| {});
        assert_eq!(result.expect("run"), DownloadResult::Cancelled);
        assert!(!newer_flag.load(Ordering::Acquire), "not yet cancelled");
        downloads.cancel();
        assert!(newer_flag.load(Ordering::Acquire), "cancel reaches it");
        drop(newer);
    }

    #[test]
    fn shutdown_cancels_and_returns_once_the_attempt_ends() {
        let downloads = RecognizerDownloads::default();
        let attempt = downloads.begin();
        let (ended_tx, ended_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            attempt.run(
                10,
                |cancel, _| {
                    while !cancel.load(Ordering::Acquire) {
                        std::thread::yield_now();
                    }
                    ended_tx.send(()).expect("report the cancel");
                    Err(PortError::Cancelled)
                },
                &|_| {},
            )
        });
        let started = Instant::now();
        downloads.shutdown_within(Duration::from_secs(30));
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "returned early"
        );
        ended_rx.try_recv().expect("the download saw the flag");
        let result = worker.join().expect("join").expect("run");
        assert_eq!(result, DownloadResult::Cancelled);
    }

    #[test]
    fn shutdown_returns_within_a_bounded_wait_when_the_attempt_never_ends() {
        let downloads = RecognizerDownloads::default();
        let attempt = downloads.begin();
        let started = Instant::now();
        downloads.shutdown_within(Duration::from_millis(50));
        assert!(started.elapsed() >= Duration::from_millis(50), "it waited");
        assert!(started.elapsed() < Duration::from_secs(5), "and gave up");
        assert!(attempt.cancel.load(Ordering::Acquire), "flag set");
    }
}
