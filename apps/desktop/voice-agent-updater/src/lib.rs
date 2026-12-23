//! Isolated macOS Sparkle 2 updater controller, platform driver trait and safe runtime bridge for
//! the Voice Agent desktop shell.
//!
//! Only `apps/desktop/src-tauri` depends on this crate (macOS targets). On macOS a private
//! Objective-C shim (`objc/sparkle_bridge.m`) validates and dynamically loads
//! `Contents/Frameworks/Sparkle.framework` at runtime; everywhere else an inert driver reports
//! `unconfigured`. Automatic checks use Sparkle's own user default and scheduler: this crate
//! never schedules a check itself.

#![deny(unsafe_code)]

#[cfg(target_os = "macos")]
mod macos;
mod state;

use std::cmp::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

pub use state::{
    CheckFailure, MAX_SAFE_JS_INTEGER, OfferedUpdate, UpdateConfig, UpdateErrorKind, UpdateFailure,
    UpdateStatus, UpdaterAction, UpdaterSnapshot, compare_positive_decimal_builds,
    is_positive_decimal_build, is_private_network_host,
};

#[cfg(any(target_os = "macos", test))]
const POST_UPDATE_REOPEN_DELAY: std::time::Duration = std::time::Duration::from_secs(10);

#[cfg(any(target_os = "macos", test))]
fn reopen_after_update_with(
    take_flag: impl FnOnce() -> bool,
    wait: impl FnOnce(std::time::Duration),
    open: impl FnOnce() -> bool,
) -> bool {
    if !take_flag() {
        return false;
    }
    wait(POST_UPDATE_REOPEN_DELAY);
    open()
}

/// After a Sparkle update, wait for macOS to refresh its Local Network cache and
/// open a fresh app instance. Returns whether the caller should exit.
#[must_use]
pub fn reopen_after_update_if_needed() -> bool {
    #[cfg(target_os = "macos")]
    {
        reopen_after_update_with(
            macos::take_post_update_reopen_flag,
            std::thread::sleep,
            macos::reopen_main_bundle,
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Timeout in seconds to wait for Sparkle to confirm cancelling an active or staged update
/// session during an ordinary Quit before failing closed.
pub const QUIT_CANCEL_TIMEOUT_SECS: u64 = 5;

/// Wall-clock source in whole Unix seconds.
pub trait UpdaterClock: Send + Sync {
    /// Returns the current Unix timestamp in whole seconds.
    fn now_secs(&self) -> u64;
}

/// Production wall clock backed by [`std::time::SystemTime`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl UpdaterClock for SystemClock {
    fn now_secs(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs())
            .min(MAX_SAFE_JS_INTEGER)
    }
}

/// An install was refused because a live conversation is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstallRefused;

/// Install admission gate: an update may only install when no live conversation is running.
pub trait InstallGate: Send + Sync {
    /// Reserves the app for an install, or refuses while a conversation is live. While the
    /// reservation is held no new conversation may start.
    ///
    /// # Errors
    ///
    /// Returns [`InstallRefused`] when a conversation is live.
    fn try_begin_update_install(&self) -> Result<(), InstallRefused>;

    /// Releases a reservation after a failed or cancelled install.
    fn release_update_install(&self);
}

/// Safe error sentinel returned when a platform driver synchronously refuses an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriverError;

/// Embedded bundle metadata discovered by the platform driver at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverConfig {
    /// Installed display version and numeric build string.
    pub config: UpdateConfig,
    /// Whether the configured `SUFeedURL` host targets a private/local network.
    pub feed_is_private: bool,
}

/// Safe driver-level classification of an update feed check failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DriverCheckError {
    /// Transport/network reachability failure.
    UnreachableNetwork,
    /// TLS certificate or handshake failure.
    Tls,
    /// HTTP 4xx/5xx error (server was reached).
    HttpStatus,
    /// Appcast parse, signature or validation failure.
    FeedOrSignature,
    /// Check was cancelled.
    Cancelled,
    /// Any other failure.
    Other,
}

/// Synchronous result of initiating ordinary-Quit cancellation in the driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuitCancelStart {
    /// No active Sparkle cycle remained; exiting immediately is safe.
    SafeNow,
    /// Cancellation was sent; wait for confirmation before exiting.
    Pending,
    /// Cancellation could not be started; fail closed and keep the app open.
    Failed,
}

/// Decision for a quit request (and for `AppKit`'s `applicationShouldTerminate:` hook).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppKitTerminateDecision {
    /// Safe to terminate immediately.
    TerminateNow,
    /// Asynchronous cancellation in progress; the app exits itself when it completes.
    TerminateLater,
    /// Fail closed and keep the app open.
    TerminateCancel,
}

/// Platform driver isolating macOS Sparkle 2 FFI from updater policy and tests.
pub trait SparkleDriver: Send + Sync {
    /// Probes bundle metadata and the embedded `Sparkle.framework`. Returns `None` for
    /// unconfigured or non-macOS builds.
    fn probe_config(&self) -> Option<DriverConfig>;

    /// Initializes the underlying updater and attaches driver callbacks.
    ///
    /// # Errors
    ///
    /// Returns [`DriverError`] if the driver refuses to start.
    fn start(&self, callbacks: Arc<dyn DriverCallbacks>) -> Result<(), DriverError>;

    /// Whether `SPUUpdater.automaticallyChecksForUpdates` is on.
    fn auto_check(&self) -> bool;

    /// Sets `SPUUpdater.automaticallyChecksForUpdates`, which Sparkle persists and schedules.
    fn set_auto_check(&self, enabled: bool);

    /// `SPUUpdater.lastUpdateCheckDate` in Unix seconds, or `None` when absent.
    fn last_check_date(&self) -> Option<u64>;

    /// Starts a silent feed check correlated with `session_id`.
    ///
    /// # Errors
    ///
    /// Returns [`DriverError`] if the driver synchronously refuses to start.
    fn start_check(&self, session_id: u64) -> Result<(), DriverError>;

    /// Replies to a pending offer for `session_id` (`true` to download, `false` to dismiss).
    ///
    /// # Errors
    ///
    /// Returns [`DriverError`] if no matching pending offer exists.
    fn reply_offer(&self, session_id: u64, download: bool) -> Result<(), DriverError>;

    /// Replies `Install` to a pending ready-to-install prompt for `session_id`.
    ///
    /// # Errors
    ///
    /// Returns [`DriverError`] if no matching pending install prompt exists.
    fn reply_install(&self, session_id: u64) -> Result<(), DriverError>;

    /// Cancels an active or staged Sparkle session so an ordinary Quit never installs it.
    fn cancel_for_ordinary_quit(&self, session_id: u64) -> QuitCancelStart;

    /// Arms a one-shot quit-cancellation timeout for `session_id`.
    fn arm_quit_timeout(&self, session_id: u64, delay_secs: u64);

    /// Disarms any pending quit-cancellation timeout.
    fn disarm_quit_timeout(&self);

    /// Delivers the deferred `AppKit` termination reply (`true` to exit, `false` to stay open).
    fn reply_appkit_terminate(&self, allow: bool);

    /// Tears down timers and native state on shutdown.
    fn shutdown(&self);
}

/// Callbacks delivered from the platform driver into the controller.
pub trait DriverCallbacks: Send + Sync {
    /// Sparkle's own scheduler is about to run a check. Returns the new session id when the
    /// controller allows it, or `None` to refuse it (for example while an update is staged).
    fn on_scheduled_check(&self) -> Option<u64>;

    /// Feed check found a candidate release for `session_id`.
    fn on_update_found(
        &self,
        session_id: u64,
        version: String,
        build: String,
        release_notes: Option<String>,
    );

    /// Feed check completed with an authenticated no-update response.
    fn on_no_update(&self, session_id: u64);

    /// Feed check failed for `session_id`.
    fn on_check_error(&self, session_id: u64, error: DriverCheckError);

    /// Download progress update for `session_id`.
    fn on_download_progress(
        &self,
        session_id: u64,
        bytes_downloaded: u64,
        bytes_total: Option<u64>,
    );

    /// Download finished and signature/extraction verification started.
    fn on_verifying(&self, session_id: u64);

    /// Verified package is staged and waiting for an explicit install.
    fn on_ready_to_install(&self, session_id: u64);

    /// macOS installation authorization was cancelled for `session_id`.
    fn on_install_auth_cancelled(&self, session_id: u64, can_retry_immediately: bool);

    /// Post-check failure (`Download`, `Verify`, `Swap` or `Relaunch`).
    fn on_phase_error(&self, session_id: u64, failure: UpdateFailure);

    /// Driver confirmed active session cancellation for ordinary Quit.
    fn on_quit_cancel_confirmed(&self, session_id: u64);

    /// Driver reported ordinary-Quit cancellation failed.
    fn on_quit_cancel_failed(&self, session_id: u64);

    /// Ordinary-Quit cancellation timed out.
    fn on_quit_cancel_timeout(&self, session_id: u64);

    /// `AppKit` invoked `applicationShouldTerminate:`.
    fn on_appkit_should_terminate(&self, sparkle_authorized: bool) -> AppKitTerminateDecision;
}

/// Inert non-macOS (or unconfigured) [`SparkleDriver`] that always reports `unconfigured`.
#[derive(Debug, Default, Clone, Copy)]
pub struct InertDriver;

impl SparkleDriver for InertDriver {
    fn probe_config(&self) -> Option<DriverConfig> {
        None
    }

    fn start(&self, _callbacks: Arc<dyn DriverCallbacks>) -> Result<(), DriverError> {
        Err(DriverError)
    }

    fn auto_check(&self) -> bool {
        false
    }

    fn set_auto_check(&self, _enabled: bool) {}

    fn last_check_date(&self) -> Option<u64> {
        None
    }

    fn start_check(&self, _session_id: u64) -> Result<(), DriverError> {
        Err(DriverError)
    }

    fn reply_offer(&self, _session_id: u64, _download: bool) -> Result<(), DriverError> {
        Err(DriverError)
    }

    fn reply_install(&self, _session_id: u64) -> Result<(), DriverError> {
        Err(DriverError)
    }

    fn cancel_for_ordinary_quit(&self, _session_id: u64) -> QuitCancelStart {
        QuitCancelStart::SafeNow
    }

    fn arm_quit_timeout(&self, _session_id: u64, _delay_secs: u64) {}

    fn disarm_quit_timeout(&self) {}

    fn reply_appkit_terminate(&self, _allow: bool) {}

    fn shutdown(&self) {}
}

/// Maps a driver check error and feed host privacy into the safe [`CheckFailure`] classification.
#[must_use]
pub const fn classify_check_error(feed_is_private: bool, error: DriverCheckError) -> CheckFailure {
    match (feed_is_private, error) {
        (true, DriverCheckError::UnreachableNetwork) => CheckFailure::UnreachablePrivateFeed,
        (
            false,
            DriverCheckError::UnreachableNetwork
            | DriverCheckError::Tls
            | DriverCheckError::HttpStatus
            | DriverCheckError::FeedOrSignature
            | DriverCheckError::Cancelled
            | DriverCheckError::Other,
        )
        | (
            true,
            DriverCheckError::Tls
            | DriverCheckError::HttpStatus
            | DriverCheckError::FeedOrSignature
            | DriverCheckError::Cancelled
            | DriverCheckError::Other,
        ) => CheckFailure::Other,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OfferIdentity {
    version: String,
    build: String,
}

impl OfferIdentity {
    fn from_offer(offer: &OfferedUpdate) -> Self {
        Self {
            version: offer.version.clone(),
            build: offer.build.clone(),
        }
    }

    fn matches(&self, offer: &OfferedUpdate) -> bool {
        self.version == offer.version && self.build == offer.build
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingRetry {
    Download(OfferIdentity),
    Install(OfferIdentity),
    InstallAfterDownload(OfferIdentity),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenState {
    None,
    OfferPending,
    InstallPending,
    InstallSent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuitSource {
    Exit,
    AppKit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuitState {
    Idle,
    Cancelling {
        session_id: u64,
        exit_requested: bool,
        appkit_waiting: bool,
        deadline_secs: u64,
    },
    Completed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PhaseKind {
    Unconfigured,
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading,
    Verifying,
    ReadyToRestart,
    Blocked,
    Installing,
    Error(UpdateErrorKind),
}

impl PhaseKind {
    const fn from_status(status: &UpdateStatus) -> Self {
        match status {
            UpdateStatus::Unconfigured { .. } => Self::Unconfigured,
            UpdateStatus::Idle { .. } => Self::Idle,
            UpdateStatus::Checking { .. } => Self::Checking,
            UpdateStatus::UpToDate { .. } => Self::UpToDate,
            UpdateStatus::Available { .. } => Self::Available,
            UpdateStatus::Downloading { .. } => Self::Downloading,
            UpdateStatus::Verifying { .. } => Self::Verifying,
            UpdateStatus::ReadyToRestart { .. } => Self::ReadyToRestart,
            UpdateStatus::Blocked { .. } => Self::Blocked,
            UpdateStatus::Installing { .. } => Self::Installing,
            UpdateStatus::Error { kind, .. } => Self::Error(*kind),
        }
    }
}

struct Inner {
    config: Option<UpdateConfig>,
    installed_version: String,
    feed_is_private: bool,
    status: UpdateStatus,
    offer: Option<OfferedUpdate>,
    last_check: Option<u64>,
    auto_check: bool,
    last_emitted: UpdaterSnapshot,
    next_session_id: u64,
    active_session_id: Option<u64>,
    token: TokenState,
    install_gating_session: Option<u64>,
    reserved_session: Option<u64>,
    pending_retry: Option<PendingRetry>,
    quit_state: QuitState,
}

impl Inner {
    fn new(driver_config: Option<DriverConfig>, installed_version: String) -> Self {
        let (config, feed_is_private) = match driver_config {
            Some(dc) => (Some(dc.config), dc.feed_is_private),
            None => (None, false),
        };
        let status = match &config {
            Some(cfg) => UpdateStatus::Idle {
                config: cfg.clone(),
                last_successful_check: None,
            },
            None => UpdateStatus::Unconfigured {
                installed_version: installed_version.clone(),
            },
        };
        let last_emitted = UpdaterSnapshot {
            status: status.clone(),
            offer: None,
            auto_check: false,
        };
        Self {
            config,
            installed_version,
            feed_is_private,
            status,
            offer: None,
            last_check: None,
            auto_check: false,
            last_emitted,
            next_session_id: 0,
            active_session_id: None,
            token: TokenState::None,
            install_gating_session: None,
            reserved_session: None,
            pending_retry: None,
            quit_state: QuitState::Idle,
        }
    }

    fn snapshot(&self) -> UpdaterSnapshot {
        UpdaterSnapshot {
            status: self.status.clone(),
            offer: self.offer.clone(),
            auto_check: self.config.is_some() && self.auto_check,
        }
    }

    fn config(&self) -> Option<UpdateConfig> {
        self.config.clone()
    }

    fn phase(&self) -> PhaseKind {
        PhaseKind::from_status(&self.status)
    }

    fn set_seeded_last_check(&mut self, last_check: Option<u64>) {
        self.last_check = last_check;
        if let Some(config) = self.config() {
            self.status = UpdateStatus::Idle {
                config,
                last_successful_check: last_check,
            };
        }
    }

    fn allocate_session(&mut self) -> u64 {
        self.next_session_id = self.next_session_id.saturating_add(1);
        self.active_session_id = Some(self.next_session_id);
        self.token = TokenState::None;
        self.next_session_id
    }

    fn clear_session(&mut self) {
        self.active_session_id = None;
        self.token = TokenState::None;
    }

    fn queue_emit_if_changed(&mut self, effects: &mut Vec<Effect>) {
        let current = self.snapshot();
        if current != self.last_emitted {
            self.last_emitted = current.clone();
            effects.push(Effect::Emit(Box::new(current)));
        }
    }

    fn take_reservation(&mut self, session_id: u64) -> bool {
        if self.reserved_session == Some(session_id) {
            self.reserved_session = None;
            true
        } else {
            false
        }
    }

    fn fail_closed_unconfigured(&mut self, effects: &mut Vec<Effect>) {
        self.config = None;
        self.feed_is_private = false;
        self.status = UpdateStatus::Unconfigured {
            installed_version: self.installed_version.clone(),
        };
        self.offer = None;
        self.clear_session();
        self.pending_retry = None;
        self.queue_emit_if_changed(effects);
    }

    fn record_up_to_date(&mut self, now: u64) {
        let Some(config) = self.config() else {
            return;
        };
        self.last_check = Some(now);
        self.status = UpdateStatus::UpToDate {
            config,
            last_successful_check: self.last_check,
        };
    }

    fn record_available(&mut self, now: u64, offer: &OfferedUpdate) {
        let Some(config) = self.config() else {
            return;
        };
        self.last_check = Some(now);
        self.status = UpdateStatus::Available {
            config,
            last_successful_check: self.last_check,
            version: offer.version.clone(),
            build: offer.build.clone(),
            release_notes: offer.release_notes.clone(),
        };
    }

    /// A failed check never changes the last successful check.
    fn record_check_failure(&mut self, failure: CheckFailure) {
        let Some(config) = self.config() else {
            return;
        };
        self.status = UpdateStatus::error(config, self.last_check, UpdateFailure::Check(failure));
    }

    fn record_failure(&mut self, failure: UpdateFailure) {
        let Some(config) = self.config() else {
            return;
        };
        self.status = UpdateStatus::error(config, self.last_check, failure);
    }

    fn checking(&mut self) {
        let Some(config) = self.config() else {
            return;
        };
        self.status = UpdateStatus::Checking {
            config,
            last_successful_check: self.last_check,
        };
    }

    fn downloading(&mut self, bytes_downloaded: u64, bytes_total: Option<u64>) {
        let Some(config) = self.config() else {
            return;
        };
        self.status = UpdateStatus::Downloading {
            config,
            last_successful_check: self.last_check,
            bytes_downloaded,
            bytes_total,
        };
    }

    /// Falls back to the retained offer (`available`) or `idle` after a cancelled session.
    fn settle_after_session(&mut self) {
        let Some(config) = self.config() else {
            return;
        };
        self.status = match self.offer.clone() {
            Some(offer) => UpdateStatus::Available {
                config,
                last_successful_check: self.last_check,
                version: offer.version,
                build: offer.build,
                release_notes: offer.release_notes,
            },
            None => UpdateStatus::Idle {
                config,
                last_successful_check: self.last_check,
            },
        };
    }

    fn activate_started_check(&mut self, effects: &mut Vec<Effect>) {
        let sid = self.allocate_session();
        self.checking();
        self.queue_emit_if_changed(effects);
        effects.push(Effect::StartCheck(sid));
    }

    fn start_manual_check(&mut self, effects: &mut Vec<Effect>) {
        self.activate_started_check(effects);
    }

    fn recover_late_quit_cancel(&mut self, session_id: u64, effects: &mut Vec<Effect>) {
        if self.quit_state != QuitState::Idle || self.active_session_id != Some(session_id) {
            return;
        }
        let phase = self.phase();
        if self.take_reservation(session_id) {
            effects.push(Effect::ReleaseReservation);
        }
        self.clear_session();
        self.pending_retry = None;
        match phase {
            PhaseKind::Checking => {
                self.offer = None;
                self.record_check_failure(CheckFailure::Other);
                self.queue_emit_if_changed(effects);
            }
            PhaseKind::Downloading => {
                self.record_failure(UpdateFailure::Download);
                self.queue_emit_if_changed(effects);
            }
            PhaseKind::Verifying => {
                self.record_failure(UpdateFailure::Verify);
                self.queue_emit_if_changed(effects);
            }
            PhaseKind::ReadyToRestart | PhaseKind::Blocked => {
                self.settle_after_session();
                self.queue_emit_if_changed(effects);
            }
            PhaseKind::Unconfigured
            | PhaseKind::Idle
            | PhaseKind::UpToDate
            | PhaseKind::Available
            | PhaseKind::Installing
            | PhaseKind::Error(_) => {}
        }
    }
}

enum Effect {
    Emit(Box<UpdaterSnapshot>),
    StartCheck(u64),
    ReplyOffer { session_id: u64, download: bool },
    ReplyInstall(u64),
    ReleaseReservation,
    DisarmQuitTimeout,
    ReplyAppKitTerminate(bool),
    SafeExit,
    BeginInstallGate(u64),
}

/// Platform-neutral updater state machine wrapping an [`InstallGate`] and a [`SparkleDriver`].
pub struct Controller<D: SparkleDriver, G: InstallGate, C: UpdaterClock> {
    driver: Arc<D>,
    gate: Arc<G>,
    clock: Arc<C>,
    on_change: Arc<dyn Fn(UpdaterSnapshot) + Send + Sync>,
    on_safe_exit: Arc<dyn Fn() + Send + Sync>,
    inner: Mutex<Inner>,
}

impl<D: SparkleDriver + 'static, G: InstallGate + 'static, C: UpdaterClock + 'static>
    Controller<D, G, C>
{
    /// Probes the driver and initializes Sparkle when the build is configured. Reads the
    /// automatic-check setting and the last check date back from the driver.
    #[must_use]
    pub fn start(
        driver: Arc<D>,
        gate: Arc<G>,
        clock: Arc<C>,
        installed_version: String,
        on_change: Arc<dyn Fn(UpdaterSnapshot) + Send + Sync>,
        on_safe_exit: Arc<dyn Fn() + Send + Sync>,
    ) -> Arc<Self> {
        let probed = driver.probe_config();
        let configured = probed.is_some();
        let controller = Arc::new(Self {
            driver,
            gate,
            clock,
            on_change,
            on_safe_exit,
            inner: Mutex::new(Inner::new(probed, installed_version)),
        });
        if !configured {
            return controller;
        }

        let callbacks: Arc<dyn DriverCallbacks> = controller.clone();
        if controller.driver.start(callbacks).is_err() {
            let mut effects = Vec::new();
            controller.lock().fail_closed_unconfigured(&mut effects);
            controller.run_effects(effects);
            return controller;
        }

        let last_check = controller
            .driver
            .last_check_date()
            .map(|secs| secs.min(MAX_SAFE_JS_INTEGER));
        let auto_check = controller.driver.auto_check();
        {
            let mut inner = controller.lock();
            inner.auto_check = auto_check;
            inner.set_seeded_last_check(last_check);
            inner.last_emitted = inner.snapshot();
        }
        controller
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns the current [`UpdaterSnapshot`].
    #[must_use]
    pub fn snapshot(&self) -> UpdaterSnapshot {
        self.lock().snapshot()
    }

    /// Sets Sparkle's automatic daily check, reads the setting back from the driver and returns
    /// the resulting snapshot. A no-op on an unconfigured build.
    pub fn set_auto_check(&self, enabled: bool) -> UpdaterSnapshot {
        if self.lock().config.is_none() {
            return self.snapshot();
        }
        self.driver.set_auto_check(enabled);
        let read_back = self.driver.auto_check();
        let mut effects = Vec::new();
        {
            let mut inner = self.lock();
            inner.auto_check = read_back;
            inner.queue_emit_if_changed(&mut effects);
        }
        self.run_effects(effects);
        self.snapshot()
    }

    /// Executes an explicit user [`UpdaterAction`] and returns the resulting snapshot.
    /// Inapplicable actions are no-ops and emit no event.
    pub fn act(self: &Arc<Self>, action: UpdaterAction) -> UpdaterSnapshot {
        let mut effects = Vec::new();
        {
            let mut inner = self.lock();
            if inner.config.is_none() || inner.quit_state != QuitState::Idle {
                return inner.snapshot();
            }
            let phase = inner.phase();
            match action {
                UpdaterAction::Check => Self::handle_check_action(&mut inner, phase, &mut effects),
                UpdaterAction::Download => {
                    Self::handle_download_action(&mut inner, phase, &mut effects);
                }
                UpdaterAction::Install => {
                    Self::handle_install_action(&mut inner, phase, &mut effects);
                }
            }
        }
        self.run_effects(effects);
        self.snapshot()
    }

    /// Requests an ordinary Quit (`RunEvent::ExitRequested`). An ordinary Quit never installs a
    /// staged update: it cancels the Sparkle session first. Returns
    /// [`AppKitTerminateDecision::TerminateNow`] when exiting may proceed immediately; otherwise
    /// the caller must keep the app open, and `on_safe_exit` fires once the cancellation is
    /// confirmed.
    pub fn request_ordinary_quit(&self) -> AppKitTerminateDecision {
        self.begin_ordinary_quit(QuitSource::Exit, false)
    }

    /// Tears down native driver resources on `RunEvent::Exit`.
    pub fn shutdown(&self) {
        self.driver.disarm_quit_timeout();
        self.driver.shutdown();
    }

    fn handle_check_action(inner: &mut Inner, phase: PhaseKind, effects: &mut Vec<Effect>) {
        match phase {
            PhaseKind::Idle
            | PhaseKind::UpToDate
            | PhaseKind::Available
            | PhaseKind::Error(
                UpdateErrorKind::Check
                | UpdateErrorKind::Download
                | UpdateErrorKind::Verify
                | UpdateErrorKind::Swap
                | UpdateErrorKind::Relaunch,
            ) => {
                if inner.token == TokenState::OfferPending
                    && let Some(old_sid) = inner.active_session_id
                {
                    effects.push(Effect::ReplyOffer {
                        session_id: old_sid,
                        download: false,
                    });
                    inner.clear_session();
                }
                inner.pending_retry = None;
                inner.offer = None;
                inner.start_manual_check(effects);
            }
            PhaseKind::Unconfigured
            | PhaseKind::Checking
            | PhaseKind::Downloading
            | PhaseKind::Verifying
            | PhaseKind::ReadyToRestart
            | PhaseKind::Blocked
            | PhaseKind::Installing => {}
        }
    }

    fn handle_download_action(inner: &mut Inner, phase: PhaseKind, effects: &mut Vec<Effect>) {
        match phase {
            PhaseKind::Available => {
                if inner.config.is_none() {
                    return;
                }
                if inner.token == TokenState::OfferPending
                    && let Some(sid) = inner.active_session_id
                {
                    inner.token = TokenState::None;
                    inner.pending_retry = None;
                    inner.downloading(0, None);
                    inner.queue_emit_if_changed(effects);
                    effects.push(Effect::ReplyOffer {
                        session_id: sid,
                        download: true,
                    });
                } else if let Some(expected) = inner.offer.as_ref().map(OfferIdentity::from_offer) {
                    inner.pending_retry = Some(PendingRetry::Download(expected));
                    inner.start_manual_check(effects);
                }
            }
            PhaseKind::Error(UpdateErrorKind::Download | UpdateErrorKind::Verify) => {
                let Some(expected) = inner.offer.as_ref().map(OfferIdentity::from_offer) else {
                    return;
                };
                inner.pending_retry = Some(PendingRetry::Download(expected));
                inner.start_manual_check(effects);
            }
            PhaseKind::Unconfigured
            | PhaseKind::Idle
            | PhaseKind::Checking
            | PhaseKind::UpToDate
            | PhaseKind::Downloading
            | PhaseKind::Verifying
            | PhaseKind::ReadyToRestart
            | PhaseKind::Blocked
            | PhaseKind::Installing
            | PhaseKind::Error(
                UpdateErrorKind::Check | UpdateErrorKind::Swap | UpdateErrorKind::Relaunch,
            ) => {}
        }
    }

    fn handle_install_action(inner: &mut Inner, phase: PhaseKind, effects: &mut Vec<Effect>) {
        match phase {
            PhaseKind::ReadyToRestart
            | PhaseKind::Blocked
            | PhaseKind::Error(UpdateErrorKind::Swap) => {
                if inner.install_gating_session.is_some() || inner.token == TokenState::InstallSent
                {
                    return;
                }
                if inner.token == TokenState::InstallPending
                    && let Some(sid) = inner.active_session_id
                {
                    inner.install_gating_session = Some(sid);
                    effects.push(Effect::BeginInstallGate(sid));
                } else if let Some(expected) = inner.offer.as_ref().map(OfferIdentity::from_offer) {
                    inner.pending_retry = Some(PendingRetry::Install(expected));
                    inner.start_manual_check(effects);
                }
            }
            PhaseKind::Unconfigured
            | PhaseKind::Idle
            | PhaseKind::Checking
            | PhaseKind::UpToDate
            | PhaseKind::Available
            | PhaseKind::Downloading
            | PhaseKind::Verifying
            | PhaseKind::Installing
            | PhaseKind::Error(
                UpdateErrorKind::Check
                | UpdateErrorKind::Download
                | UpdateErrorKind::Verify
                | UpdateErrorKind::Relaunch,
            ) => {}
        }
    }

    fn begin_ordinary_quit(
        &self,
        source: QuitSource,
        sparkle_authorized: bool,
    ) -> AppKitTerminateDecision {
        let now = self.clock.now_secs();
        let mut effects = Vec::new();
        let (decision, cancel_sid) = {
            let mut inner = self.lock();
            Self::plan_ordinary_quit(&mut inner, source, sparkle_authorized, now, &mut effects)
        };
        self.run_effects(effects);
        match cancel_sid {
            Some(sid) => self.drive_quit_cancel(sid, source),
            None => decision,
        }
    }

    fn plan_ordinary_quit(
        inner: &mut Inner,
        source: QuitSource,
        sparkle_authorized: bool,
        now: u64,
        _effects: &mut Vec<Effect>,
    ) -> (AppKitTerminateDecision, Option<u64>) {
        match inner.quit_state {
            QuitState::Completed => (AppKitTerminateDecision::TerminateNow, None),
            QuitState::Cancelling {
                ref mut exit_requested,
                ref mut appkit_waiting,
                ..
            } => {
                let decision = if source == QuitSource::AppKit {
                    *appkit_waiting = true;
                    AppKitTerminateDecision::TerminateLater
                } else {
                    *exit_requested = true;
                    AppKitTerminateDecision::TerminateCancel
                };
                (decision, None)
            }
            QuitState::Idle => {
                if inner.phase() == PhaseKind::Installing {
                    if sparkle_authorized && inner.reserved_session.is_some() {
                        inner.quit_state = QuitState::Completed;
                        (AppKitTerminateDecision::TerminateNow, None)
                    } else {
                        (AppKitTerminateDecision::TerminateCancel, None)
                    }
                } else if let Some(sid) = inner.active_session_id {
                    inner.pending_retry = None;
                    inner.quit_state = QuitState::Cancelling {
                        session_id: sid,
                        exit_requested: source == QuitSource::Exit,
                        appkit_waiting: source == QuitSource::AppKit,
                        deadline_secs: now.saturating_add(QUIT_CANCEL_TIMEOUT_SECS),
                    };
                    (AppKitTerminateDecision::TerminateLater, Some(sid))
                } else {
                    inner.quit_state = QuitState::Completed;
                    (AppKitTerminateDecision::TerminateNow, None)
                }
            }
        }
    }

    fn drive_quit_cancel(&self, sid: u64, source: QuitSource) -> AppKitTerminateDecision {
        match self.driver.cancel_for_ordinary_quit(sid) {
            QuitCancelStart::SafeNow => {
                let mut done_effects = Vec::new();
                {
                    let mut inner = self.lock();
                    if let QuitState::Cancelling {
                        session_id,
                        appkit_waiting,
                        ..
                    } = inner.quit_state
                        && session_id == sid
                    {
                        inner.clear_session();
                        inner.quit_state = QuitState::Completed;
                        done_effects.push(Effect::DisarmQuitTimeout);
                        if source == QuitSource::Exit && appkit_waiting {
                            done_effects.push(Effect::ReplyAppKitTerminate(true));
                        }
                    }
                }
                self.run_effects(done_effects);
                AppKitTerminateDecision::TerminateNow
            }
            QuitCancelStart::Pending => {
                let arm_timeout = matches!(
                    self.lock().quit_state,
                    QuitState::Cancelling { session_id, .. } if session_id == sid
                );
                if arm_timeout {
                    self.driver.arm_quit_timeout(sid, QUIT_CANCEL_TIMEOUT_SECS);
                }
                AppKitTerminateDecision::TerminateLater
            }
            QuitCancelStart::Failed => {
                let mut fail_effects = Vec::new();
                {
                    let mut inner = self.lock();
                    if let QuitState::Cancelling {
                        session_id,
                        appkit_waiting,
                        ..
                    } = inner.quit_state
                        && session_id == sid
                    {
                        inner.quit_state = QuitState::Idle;
                        fail_effects.push(Effect::DisarmQuitTimeout);
                        if source == QuitSource::Exit && appkit_waiting {
                            fail_effects.push(Effect::ReplyAppKitTerminate(false));
                        }
                    }
                }
                self.run_effects(fail_effects);
                AppKitTerminateDecision::TerminateCancel
            }
        }
    }

    fn execute_install_gate(&self, session_id: u64) {
        let gate_result = self.gate.try_begin_update_install();
        let mut effects = Vec::new();
        {
            let mut inner = self.lock();
            if inner.install_gating_session == Some(session_id) {
                inner.install_gating_session = None;
            }
            let still_valid = inner.quit_state == QuitState::Idle
                && inner.active_session_id == Some(session_id)
                && inner.token == TokenState::InstallPending;
            match (still_valid, inner.config(), gate_result) {
                (true, Some(config), Ok(())) => {
                    inner.reserved_session = Some(session_id);
                    inner.token = TokenState::InstallSent;
                    inner.status = UpdateStatus::Installing {
                        config,
                        last_successful_check: inner.last_check,
                    };
                    inner.queue_emit_if_changed(&mut effects);
                    effects.push(Effect::ReplyInstall(session_id));
                }
                (true, Some(config), Err(InstallRefused)) => {
                    inner.status = UpdateStatus::Blocked {
                        config,
                        last_successful_check: inner.last_check,
                    };
                    inner.queue_emit_if_changed(&mut effects);
                }
                (_, _, Ok(())) => effects.push(Effect::ReleaseReservation),
                (_, _, Err(InstallRefused)) => {}
            }
        }
        self.run_effects(effects);
    }

    fn run_effects(&self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::Emit(snapshot) => (self.on_change)(*snapshot),
                Effect::StartCheck(session_id) => {
                    if self.driver.start_check(session_id).is_err() {
                        self.handle_start_check_refusal(session_id);
                    }
                }
                Effect::ReplyOffer {
                    session_id,
                    download,
                } => {
                    if self.driver.reply_offer(session_id, download).is_err() && download {
                        self.handle_download_reply_failure(session_id);
                    }
                }
                Effect::ReplyInstall(session_id) => {
                    if self.driver.reply_install(session_id).is_err() {
                        self.handle_install_reply_failure(session_id);
                    }
                }
                Effect::ReleaseReservation => self.gate.release_update_install(),
                Effect::DisarmQuitTimeout => self.driver.disarm_quit_timeout(),
                Effect::ReplyAppKitTerminate(allow) => self.driver.reply_appkit_terminate(allow),
                Effect::SafeExit => (self.on_safe_exit)(),
                Effect::BeginInstallGate(session_id) => self.execute_install_gate(session_id),
            }
        }
    }

    fn handle_start_check_refusal(&self, session_id: u64) {
        let mut effects = Vec::new();
        {
            let mut inner = self.lock();
            if inner.active_session_id != Some(session_id) {
                return;
            }
            inner.clear_session();
            inner.pending_retry = None;
            inner.offer = None;
            inner.record_check_failure(CheckFailure::Other);
            inner.queue_emit_if_changed(&mut effects);
        }
        self.run_effects(effects);
    }

    fn handle_download_reply_failure(&self, session_id: u64) {
        let mut effects = Vec::new();
        {
            let mut inner = self.lock();
            if inner.active_session_id != Some(session_id) {
                return;
            }
            inner.clear_session();
            inner.pending_retry = None;
            inner.record_failure(UpdateFailure::Download);
            inner.queue_emit_if_changed(&mut effects);
        }
        self.run_effects(effects);
    }

    fn handle_install_reply_failure(&self, session_id: u64) {
        let mut effects = Vec::new();
        {
            let mut inner = self.lock();
            if inner.active_session_id != Some(session_id) {
                return;
            }
            if inner.take_reservation(session_id) {
                effects.push(Effect::ReleaseReservation);
            }
            inner.clear_session();
            inner.pending_retry = None;
            inner.record_failure(UpdateFailure::Swap);
            inner.queue_emit_if_changed(&mut effects);
        }
        self.run_effects(effects);
    }

    fn apply_accepted_offer(
        inner: &mut Inner,
        session_id: u64,
        now: u64,
        offer: OfferedUpdate,
        effects: &mut Vec<Effect>,
    ) {
        inner.record_available(now, &offer);
        let matches_retry = match inner.pending_retry.take() {
            Some(PendingRetry::Download(expected)) if expected.matches(&offer) => {
                Some(PendingRetry::Download(expected))
            }
            Some(PendingRetry::Install(expected)) if expected.matches(&offer) => {
                Some(PendingRetry::Install(expected))
            }
            Some(
                PendingRetry::Download(_)
                | PendingRetry::Install(_)
                | PendingRetry::InstallAfterDownload(_),
            )
            | None => None,
        };
        inner.offer = Some(offer);
        inner.token = TokenState::OfferPending;
        match matches_retry {
            Some(PendingRetry::Download(_)) => {
                inner.token = TokenState::None;
                inner.downloading(0, None);
                inner.queue_emit_if_changed(effects);
                effects.push(Effect::ReplyOffer {
                    session_id,
                    download: true,
                });
            }
            Some(PendingRetry::Install(expected)) => {
                inner.token = TokenState::None;
                inner.pending_retry = Some(PendingRetry::InstallAfterDownload(expected));
                inner.downloading(0, None);
                inner.queue_emit_if_changed(effects);
                effects.push(Effect::ReplyOffer {
                    session_id,
                    download: true,
                });
            }
            Some(PendingRetry::InstallAfterDownload(_)) | None => {
                inner.queue_emit_if_changed(effects);
            }
        }
    }
}

impl<D: SparkleDriver + 'static, G: InstallGate + 'static, C: UpdaterClock + 'static>
    DriverCallbacks for Controller<D, G, C>
{
    fn on_scheduled_check(&self) -> Option<u64> {
        let mut effects = Vec::new();
        let sid = {
            let mut inner = self.lock();
            let eligible = inner.config.is_some()
                && inner.quit_state == QuitState::Idle
                && inner.active_session_id.is_none()
                && matches!(
                    inner.phase(),
                    PhaseKind::Idle
                        | PhaseKind::UpToDate
                        | PhaseKind::Available
                        | PhaseKind::Error(
                            UpdateErrorKind::Check
                                | UpdateErrorKind::Download
                                | UpdateErrorKind::Verify
                                | UpdateErrorKind::Swap
                        )
                );
            if !eligible {
                return None;
            }
            inner.pending_retry = None;
            inner.offer = None;
            let sid = inner.allocate_session();
            inner.checking();
            inner.queue_emit_if_changed(&mut effects);
            sid
        };
        self.run_effects(effects);
        Some(sid)
    }

    fn on_update_found(
        &self,
        session_id: u64,
        version: String,
        build: String,
        release_notes: Option<String>,
    ) {
        let now = self.clock.now_secs();
        let mut effects = Vec::new();
        {
            let mut inner = self.lock();
            let eligible = inner.quit_state == QuitState::Idle
                && inner.active_session_id == Some(session_id)
                && inner.phase() == PhaseKind::Checking;
            let installed_build = inner
                .config
                .as_ref()
                .filter(|_| eligible)
                .map(|cfg| cfg.installed_build.clone());
            if let Some(installed_build) = installed_build {
                match compare_positive_decimal_builds(&build, &installed_build) {
                    None => {
                        inner.clear_session();
                        inner.pending_retry = None;
                        inner.offer = None;
                        inner.record_check_failure(CheckFailure::Other);
                        effects.push(Effect::ReplyOffer {
                            session_id,
                            download: false,
                        });
                        inner.queue_emit_if_changed(&mut effects);
                    }
                    Some(Ordering::Less | Ordering::Equal) => {
                        inner.clear_session();
                        inner.pending_retry = None;
                        inner.offer = None;
                        inner.record_up_to_date(now);
                        effects.push(Effect::ReplyOffer {
                            session_id,
                            download: false,
                        });
                        inner.queue_emit_if_changed(&mut effects);
                    }
                    Some(Ordering::Greater) => {
                        let offer = OfferedUpdate {
                            version,
                            build,
                            release_notes: release_notes.filter(|s| !s.is_empty()),
                        };
                        Self::apply_accepted_offer(
                            &mut inner,
                            session_id,
                            now,
                            offer,
                            &mut effects,
                        );
                    }
                }
            } else {
                effects.push(Effect::ReplyOffer {
                    session_id,
                    download: false,
                });
            }
        }
        self.run_effects(effects);
    }

    fn on_no_update(&self, session_id: u64) {
        let now = self.clock.now_secs();
        let mut effects = Vec::new();
        {
            let mut inner = self.lock();
            if inner.quit_state != QuitState::Idle
                || inner.active_session_id != Some(session_id)
                || inner.phase() != PhaseKind::Checking
            {
                return;
            }
            inner.clear_session();
            inner.pending_retry = None;
            inner.offer = None;
            inner.record_up_to_date(now);
            inner.queue_emit_if_changed(&mut effects);
        }
        self.run_effects(effects);
    }

    fn on_check_error(&self, session_id: u64, error: DriverCheckError) {
        let mut effects = Vec::new();
        {
            let mut inner = self.lock();
            if inner.quit_state != QuitState::Idle
                || inner.active_session_id != Some(session_id)
                || inner.phase() != PhaseKind::Checking
            {
                return;
            }
            let failure = classify_check_error(inner.feed_is_private, error);
            inner.clear_session();
            inner.pending_retry = None;
            inner.offer = None;
            inner.record_check_failure(failure);
            inner.queue_emit_if_changed(&mut effects);
        }
        self.run_effects(effects);
    }

    fn on_download_progress(
        &self,
        session_id: u64,
        bytes_downloaded: u64,
        bytes_total: Option<u64>,
    ) {
        let mut effects = Vec::new();
        {
            let mut inner = self.lock();
            if inner.quit_state != QuitState::Idle
                || inner.active_session_id != Some(session_id)
                || inner.phase() != PhaseKind::Downloading
            {
                return;
            }
            inner.downloading(
                bytes_downloaded.min(MAX_SAFE_JS_INTEGER),
                bytes_total.map(|total| total.min(MAX_SAFE_JS_INTEGER)),
            );
            inner.queue_emit_if_changed(&mut effects);
        }
        self.run_effects(effects);
    }

    fn on_verifying(&self, session_id: u64) {
        let mut effects = Vec::new();
        {
            let mut inner = self.lock();
            if inner.quit_state != QuitState::Idle
                || inner.active_session_id != Some(session_id)
                || inner.phase() != PhaseKind::Downloading
            {
                return;
            }
            let Some(config) = inner.config() else {
                return;
            };
            inner.status = UpdateStatus::Verifying {
                config,
                last_successful_check: inner.last_check,
            };
            inner.queue_emit_if_changed(&mut effects);
        }
        self.run_effects(effects);
    }

    fn on_ready_to_install(&self, session_id: u64) {
        let mut effects = Vec::new();
        {
            let mut inner = self.lock();
            let valid_phase =
                matches!(inner.phase(), PhaseKind::Downloading | PhaseKind::Verifying);
            if inner.quit_state != QuitState::Idle
                || inner.active_session_id != Some(session_id)
                || !valid_phase
                || inner.token != TokenState::None
            {
                return;
            }
            let Some(config) = inner.config() else {
                return;
            };
            inner.token = TokenState::InstallPending;
            inner.status = UpdateStatus::ReadyToRestart {
                config,
                last_successful_check: inner.last_check,
            };
            let retry_install = matches!(
                (&inner.pending_retry, &inner.offer),
                (Some(PendingRetry::InstallAfterDownload(expected)), Some(offer))
                    if expected.matches(offer)
            );
            inner.pending_retry = None;
            inner.queue_emit_if_changed(&mut effects);
            if retry_install && inner.install_gating_session.is_none() {
                inner.install_gating_session = Some(session_id);
                effects.push(Effect::BeginInstallGate(session_id));
            }
        }
        self.run_effects(effects);
    }

    fn on_install_auth_cancelled(&self, session_id: u64, can_retry_immediately: bool) {
        let mut effects = Vec::new();
        {
            let mut inner = self.lock();
            let valid = match inner.phase() {
                PhaseKind::Installing => true,
                PhaseKind::Verifying | PhaseKind::ReadyToRestart | PhaseKind::Blocked => {
                    !can_retry_immediately
                }
                PhaseKind::Unconfigured
                | PhaseKind::Idle
                | PhaseKind::Checking
                | PhaseKind::UpToDate
                | PhaseKind::Available
                | PhaseKind::Downloading
                | PhaseKind::Error(_) => false,
            };
            if inner.quit_state != QuitState::Idle
                || inner.active_session_id != Some(session_id)
                || !valid
            {
                return;
            }
            if inner.take_reservation(session_id) {
                effects.push(Effect::ReleaseReservation);
            }
            let Some(config) = inner.config() else {
                drop(inner);
                self.run_effects(effects);
                return;
            };
            if can_retry_immediately {
                inner.token = TokenState::InstallPending;
                inner.status = UpdateStatus::ReadyToRestart {
                    config,
                    last_successful_check: inner.last_check,
                };
            } else {
                inner.clear_session();
                inner.settle_after_session();
            }
            inner.queue_emit_if_changed(&mut effects);
        }
        self.run_effects(effects);
    }

    fn on_phase_error(&self, session_id: u64, failure: UpdateFailure) {
        let mut effects = Vec::new();
        {
            let mut inner = self.lock();
            if inner.quit_state != QuitState::Idle || inner.active_session_id != Some(session_id) {
                return;
            }
            let phase = inner.phase();
            let valid = match failure {
                UpdateFailure::Download => matches!(phase, PhaseKind::Downloading),
                UpdateFailure::Verify => {
                    matches!(phase, PhaseKind::Downloading | PhaseKind::Verifying)
                }
                UpdateFailure::Swap | UpdateFailure::Relaunch => {
                    matches!(
                        phase,
                        PhaseKind::Installing | PhaseKind::ReadyToRestart | PhaseKind::Blocked
                    )
                }
                UpdateFailure::Check(_) => false,
            };
            if !valid {
                return;
            }
            if inner.take_reservation(session_id) {
                effects.push(Effect::ReleaseReservation);
            }
            inner.clear_session();
            inner.pending_retry = None;
            inner.record_failure(failure);
            inner.queue_emit_if_changed(&mut effects);
        }
        self.run_effects(effects);
    }

    fn on_quit_cancel_confirmed(&self, session_id: u64) {
        let mut effects = Vec::new();
        {
            let mut inner = self.lock();
            if let QuitState::Cancelling {
                session_id: expected_sid,
                exit_requested,
                appkit_waiting,
                ..
            } = inner.quit_state
            {
                if expected_sid != session_id {
                    return;
                }
                inner.clear_session();
                inner.quit_state = QuitState::Completed;
                effects.push(Effect::DisarmQuitTimeout);
                if appkit_waiting {
                    effects.push(Effect::ReplyAppKitTerminate(true));
                } else if exit_requested {
                    effects.push(Effect::SafeExit);
                }
            } else {
                inner.recover_late_quit_cancel(session_id, &mut effects);
            }
        }
        self.run_effects(effects);
    }

    fn on_quit_cancel_failed(&self, session_id: u64) {
        let mut effects = Vec::new();
        {
            let mut inner = self.lock();
            let QuitState::Cancelling {
                session_id: expected_sid,
                appkit_waiting,
                ..
            } = inner.quit_state
            else {
                return;
            };
            if expected_sid != session_id {
                return;
            }
            inner.quit_state = QuitState::Idle;
            effects.push(Effect::DisarmQuitTimeout);
            if appkit_waiting {
                effects.push(Effect::ReplyAppKitTerminate(false));
            }
        }
        self.run_effects(effects);
    }

    fn on_quit_cancel_timeout(&self, session_id: u64) {
        let now = self.clock.now_secs();
        let mut effects = Vec::new();
        {
            let mut inner = self.lock();
            let QuitState::Cancelling {
                session_id: expected_sid,
                appkit_waiting,
                deadline_secs,
                ..
            } = inner.quit_state
            else {
                return;
            };
            if expected_sid != session_id || now < deadline_secs {
                return;
            }
            inner.quit_state = QuitState::Idle;
            effects.push(Effect::DisarmQuitTimeout);
            if appkit_waiting {
                effects.push(Effect::ReplyAppKitTerminate(false));
            }
        }
        self.run_effects(effects);
    }

    fn on_appkit_should_terminate(&self, sparkle_authorized: bool) -> AppKitTerminateDecision {
        self.begin_ordinary_quit(QuitSource::AppKit, sparkle_authorized)
    }
}

#[cfg(target_os = "macos")]
type PlatformDriver = macos::MacosDriver;

#[cfg(not(target_os = "macos"))]
type PlatformDriver = InertDriver;

/// App-lifetime updater handle managed by `apps/desktop/src-tauri`.
pub struct Updater<G: InstallGate + 'static> {
    controller: Arc<Controller<PlatformDriver, G, SystemClock>>,
}

impl<G: InstallGate + 'static> Updater<G> {
    /// Starts the platform updater controller bound to `gate`.
    ///
    /// On macOS this probes `Info.plist` and dynamically loads the validated embedded
    /// `Sparkle.framework`, connecting both Sparkle's own scheduler and `AppKit`'s
    /// `applicationShouldTerminate:` to the updater. Elsewhere it installs the inert driver
    /// reporting `unconfigured`.
    #[must_use]
    pub fn start(
        gate: Arc<G>,
        installed_version: String,
        on_change: Arc<dyn Fn(UpdaterSnapshot) + Send + Sync>,
        on_safe_exit: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        #[cfg(target_os = "macos")]
        let driver = Arc::new(macos::MacosDriver::new());
        #[cfg(not(target_os = "macos"))]
        let driver = Arc::new(InertDriver);
        let controller = Controller::start(
            driver,
            gate,
            Arc::new(SystemClock),
            installed_version,
            on_change,
            on_safe_exit,
        );
        Self { controller }
    }

    /// Returns the current snapshot.
    #[must_use]
    pub fn snapshot(&self) -> UpdaterSnapshot {
        self.controller.snapshot()
    }

    /// Applies an explicit user [`UpdaterAction`] and returns the resulting snapshot.
    #[must_use]
    pub fn act(&self, action: UpdaterAction) -> UpdaterSnapshot {
        self.controller.act(action)
    }

    /// Sets Sparkle's automatic daily check and returns the read-back snapshot.
    #[must_use]
    pub fn set_auto_check(&self, enabled: bool) -> UpdaterSnapshot {
        self.controller.set_auto_check(enabled)
    }

    /// Routes an ordinary Quit through the fail-closed cancellation state machine.
    #[must_use]
    pub fn request_ordinary_quit(&self) -> AppKitTerminateDecision {
        self.controller.request_ordinary_quit()
    }

    /// Tears down native updater resources on exit.
    pub fn shutdown(&self) {
        self.controller.shutdown();
    }
}

#[cfg(test)]
mod tests;
