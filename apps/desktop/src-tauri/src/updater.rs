//! Updater wiring for the desktop shell: the live-conversation install gate over
//! [`SessionController`], the `updater-changed` emitter and the three bridge commands.
//!
//! On macOS this wraps `voice-agent-updater`; on other targets the crate is not a dependency
//! and a small inert stand-in reports `unconfigured` with the same wire shape.

use tauri::{AppHandle, Manager, State};

pub(crate) fn reopen_after_update_if_needed() -> bool {
    #[cfg(target_os = "macos")]
    {
        voice_agent_updater::reopen_after_update_if_needed()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Event name for an updater snapshot change.
pub(crate) const UPDATER_EVENT: &str = "updater-changed";

#[cfg(target_os = "macos")]
mod platform {
    use std::sync::Arc;

    use tauri::{AppHandle, Emitter, Manager};
    use voice_agent_updater::{AppKitTerminateDecision, InstallGate, InstallRefused};

    pub(crate) use voice_agent_updater::{UpdaterAction, UpdaterSnapshot};

    use super::UPDATER_EVENT;
    use crate::session::SessionController;

    /// Refuses an update install while a live conversation is running and holds a reservation
    /// that makes `SessionController::start` fail until it is released.
    pub(crate) struct SessionGate(AppHandle);

    impl InstallGate for SessionGate {
        fn try_begin_update_install(&self) -> Result<(), InstallRefused> {
            self.0
                .state::<SessionController>()
                .try_begin_update_install()
                .map_err(|_refused| InstallRefused)
        }

        fn release_update_install(&self) {
            self.0.state::<SessionController>().release_update_install();
        }
    }

    pub(crate) struct Updater(voice_agent_updater::Updater<SessionGate>);

    impl Updater {
        pub(crate) fn start(app: &AppHandle) -> Self {
            let events = app.clone();
            let exit_app = app.clone();
            Self(voice_agent_updater::Updater::start(
                Arc::new(SessionGate(app.clone())),
                app.package_info().version.to_string(),
                Arc::new(move |snapshot| drop(events.emit(UPDATER_EVENT, &snapshot))),
                Arc::new(move || {
                    let handle = exit_app.clone();
                    drop(exit_app.run_on_main_thread(move || handle.exit(0)));
                }),
            ))
        }

        pub(crate) fn snapshot(&self) -> UpdaterSnapshot {
            self.0.snapshot()
        }

        pub(crate) fn act(&self, action: UpdaterAction) -> UpdaterSnapshot {
            self.0.act(action)
        }

        pub(crate) fn set_auto_check(&self, enabled: bool) -> UpdaterSnapshot {
            self.0.set_auto_check(enabled)
        }

        /// Cancels any staged update session; `true` when quitting may proceed now.
        pub(crate) fn request_ordinary_quit(&self) -> bool {
            self.0.request_ordinary_quit() == AppKitTerminateDecision::TerminateNow
        }

        pub(crate) fn shutdown(&self) {
            self.0.shutdown();
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use serde::{Deserialize, Serialize};
    use tauri::AppHandle;

    /// Explicit user actions accepted by `updater_act`.
    #[derive(Debug, Clone, Copy, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub(crate) enum UpdaterAction {
        Check,
        Download,
        Install,
    }

    #[derive(Debug, Clone, Serialize)]
    #[serde(
        tag = "status",
        rename_all = "camelCase",
        rename_all_fields = "camelCase"
    )]
    pub(crate) enum StubStatus {
        Unconfigured { installed_version: String },
    }

    /// Always-unconfigured snapshot on targets without Sparkle.
    #[derive(Debug, Clone, Serialize)]
    #[serde(rename_all = "camelCase")]
    pub(crate) struct UpdaterSnapshot {
        status: StubStatus,
        offer: Option<()>,
        auto_check: bool,
    }

    pub(crate) struct Updater(String);

    impl Updater {
        pub(crate) fn start(app: &AppHandle) -> Self {
            Self(app.package_info().version.to_string())
        }

        pub(crate) fn snapshot(&self) -> UpdaterSnapshot {
            UpdaterSnapshot {
                status: StubStatus::Unconfigured {
                    installed_version: self.0.clone(),
                },
                offer: None,
                auto_check: false,
            }
        }

        pub(crate) fn act(&self, _action: UpdaterAction) -> UpdaterSnapshot {
            self.snapshot()
        }

        pub(crate) fn set_auto_check(&self, _enabled: bool) -> UpdaterSnapshot {
            self.snapshot()
        }

        pub(crate) fn request_ordinary_quit(&self) -> bool {
            true
        }

        pub(crate) fn shutdown(&self) {}
    }
}

pub(crate) use platform::{Updater, UpdaterAction, UpdaterSnapshot};

/// Starts the updater and manages it as app state.
pub(crate) fn start(app: &AppHandle) {
    let updater = Updater::start(app);
    let _managed = app.manage(updater);
}

/// Asks the updater whether an ordinary Quit may proceed now. `false` means a staged update
/// session is still being cancelled, so the caller keeps the app open: the updater exits the app
/// itself once the cancellation is confirmed.
pub(crate) fn request_ordinary_quit(app: &AppHandle) -> bool {
    app.try_state::<Updater>()
        .is_none_or(|updater| updater.request_ordinary_quit())
}

/// Tears down native updater resources on exit.
pub(crate) fn shutdown(app: &AppHandle) {
    if let Some(updater) = app.try_state::<Updater>() {
        updater.shutdown();
    }
}

#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri command handler signature requires State parameters by value"
)]
pub(crate) fn updater_state(updater: State<'_, Updater>) -> UpdaterSnapshot {
    updater.snapshot()
}

#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri command handler signature requires State parameters by value"
)]
pub(crate) fn updater_act(updater: State<'_, Updater>, action: UpdaterAction) -> UpdaterSnapshot {
    updater.act(action)
}

#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri command handler signature requires State parameters by value"
)]
pub(crate) fn updater_set_auto_check(
    updater: State<'_, Updater>,
    enabled: bool,
) -> UpdaterSnapshot {
    updater.set_auto_check(enabled)
}
