//! Tauri 2 desktop shell linking `voice-engine` in-process and bridging it to the Svelte frontend.

mod session;
mod settings;

use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use tauri::path::BaseDirectory;
use tauri::{AppHandle, Emitter, Manager, RunEvent, State};

use crate::session::{
    EVENT_VOICE_ENDED, EVENT_VOICE_LEVEL, EVENT_VOICE_STATE, EventEmitter, SessionController,
    VoiceEndedPayload, VoiceLevelPayload, VoiceStatePayload,
};
use crate::settings::{BUNDLED_TTS_SCRIPT_RESOURCE, Settings};

struct TauriEventEmitter(AppHandle);

impl EventEmitter for TauriEventEmitter {
    fn emit_state(&self, payload: VoiceStatePayload) {
        drop(self.0.emit(EVENT_VOICE_STATE, payload));
    }

    fn emit_level(&self, payload: VoiceLevelPayload) {
        drop(self.0.emit(EVENT_VOICE_LEVEL, payload));
    }

    fn emit_ended(&self, payload: VoiceEndedPayload) {
        drop(self.0.emit(EVENT_VOICE_ENDED, payload));
    }
}

fn default_settings_command() -> Settings {
    Settings::default_from_engine()
}

fn start_conversation_command(
    controller: &SessionController,
    settings: &Settings,
    bundled_tts_script: Option<&Path>,
    emitter: Arc<dyn EventEmitter>,
) -> Result<(), String> {
    let args = settings.to_cli_args(bundled_tts_script);
    controller.start(args, emitter)
}

fn stop_conversation_command(controller: &SessionController) {
    controller.stop();
}

#[tauri::command]
fn default_settings() -> Settings {
    default_settings_command()
}

#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri command handler signature requires owned AppHandle, State, and deserialized Settings"
)]
fn start_conversation(
    app: AppHandle,
    controller: State<'_, SessionController>,
    settings: Settings,
) -> Result<(), String> {
    let bundled_tts_script = app
        .path()
        .resolve(BUNDLED_TTS_SCRIPT_RESOURCE, BaseDirectory::Resource)
        .ok();
    let emitter: Arc<dyn EventEmitter> = Arc::new(TauriEventEmitter(app));
    start_conversation_command(
        &controller,
        &settings,
        bundled_tts_script.as_deref(),
        emitter,
    )
}

#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri command handler signature requires State parameter by value"
)]
fn stop_conversation(controller: State<'_, SessionController>) {
    stop_conversation_command(&controller);
}

#[expect(
    clippy::disallowed_methods,
    reason = "tauri::generate_context! macro expansion references std::process::exit internally"
)]
fn app_context() -> tauri::Context {
    tauri::generate_context!()
}

/// Builds and runs the Tauri 2 desktop application, stopping and joining any active
/// live session before process exit.
#[must_use]
pub fn run() -> ExitCode {
    let app = match tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(SessionController::new_production())
        .invoke_handler(tauri::generate_handler![
            default_settings,
            start_conversation,
            stop_conversation
        ])
        .build(app_context())
    {
        Ok(app) => app,
        Err(err) => {
            drop(writeln!(
                std::io::stderr(),
                "failed to build Voice Agent desktop application: {err}"
            ));
            return ExitCode::FAILURE;
        }
    };

    app.run(|app_handle, event| {
        if matches!(event, RunEvent::ExitRequested { .. } | RunEvent::Exit) {
            app_handle.state::<SessionController>().shutdown();
        }
    });
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::{Condvar, Mutex, mpsc};
    use std::time::Duration;

    use serde_json::Value;
    use tempfile::tempdir;
    use voice_engine::CliArgs;

    use super::*;
    use crate::session::{BridgeObserver, RunningSession, SessionStarter, SessionStopper};

    #[derive(Default)]
    struct TestEmitter {
        ended_tx: Mutex<Option<mpsc::Sender<VoiceEndedPayload>>>,
    }

    impl TestEmitter {
        fn channel() -> (Arc<Self>, mpsc::Receiver<VoiceEndedPayload>) {
            let (tx, rx) = mpsc::channel();
            (
                Arc::new(Self {
                    ended_tx: Mutex::new(Some(tx)),
                }),
                rx,
            )
        }
    }

    impl EventEmitter for TestEmitter {
        fn emit_state(&self, _payload: VoiceStatePayload) {}
        fn emit_level(&self, _payload: VoiceLevelPayload) {}
        fn emit_ended(&self, payload: VoiceEndedPayload) {
            if let Some(tx) = self.ended_tx.lock().expect("ended_tx mutex").as_ref() {
                drop(tx.send(payload));
            }
        }
    }

    struct TestStopper(Arc<(Mutex<bool>, Condvar)>);

    impl SessionStopper for TestStopper {
        fn stop(&self) {
            let (lock, cv) = &*self.0;
            let mut stopped = lock.lock().expect("stopped mutex");
            *stopped = true;
            cv.notify_all();
        }
    }

    struct TestRunningSession(Arc<(Mutex<bool>, Condvar)>);

    impl RunningSession for TestRunningSession {
        fn stopper(&self) -> Box<dyn SessionStopper> {
            Box::new(TestStopper(Arc::clone(&self.0)))
        }

        fn join(self: Box<Self>) -> Result<(), String> {
            let (lock, cv) = &*self.0;
            let mut stopped = lock.lock().expect("stopped mutex");
            while !*stopped {
                stopped = cv.wait(stopped).expect("stopped condvar wait");
            }
            Ok(())
        }
    }

    struct CapturingStarter {
        captured_tx: Mutex<mpsc::Sender<CliArgs>>,
    }

    impl SessionStarter for CapturingStarter {
        fn start(
            &self,
            args: CliArgs,
            _observer: Arc<BridgeObserver>,
        ) -> Result<Box<dyn RunningSession>, String> {
            drop(
                self.captured_tx
                    .lock()
                    .expect("captured_tx mutex")
                    .send(args),
            );
            Ok(Box::new(TestRunningSession(Arc::new((
                Mutex::new(false),
                Condvar::new(),
            )))))
        }
    }

    #[test]
    fn command_helpers_bridge_default_start_and_stop() {
        let defaults = default_settings_command();
        assert_eq!(
            defaults,
            Settings::from_cli_args(&CliArgs::default()),
            "default_settings command returns CliArgs::default()"
        );

        let dir = tempdir().expect("create tempdir");
        let bundled = dir.path().join("scripts").join("tts-worker.py");
        fs::create_dir_all(bundled.parent().expect("parent")).expect("create scripts dir");
        fs::write(&bundled, "# bundled\n").expect("write bundled script");

        let (captured_tx, captured_rx) = mpsc::channel();
        let controller = SessionController::with_starter(Arc::new(CapturingStarter {
            captured_tx: Mutex::new(captured_tx),
        }));

        // Idle stop is a safe no-op.
        stop_conversation_command(&controller);

        let (emitter, ended_rx) = TestEmitter::channel();
        let first_emitter: Arc<dyn EventEmitter> = Arc::<TestEmitter>::clone(&emitter);
        start_conversation_command(&controller, &defaults, Some(&bundled), first_emitter)
            .expect("start_conversation_command succeeds");

        let received_args = captured_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("starter received CliArgs");
        assert_eq!(
            received_args.tts_script, bundled,
            "start_conversation resolves bundled tts-worker.py"
        );

        let dup_err = start_conversation_command(&controller, &defaults, Some(&bundled), emitter)
            .expect_err("duplicate start must fail");
        assert!(
            dup_err.contains("already active"),
            "duplicate start reports active session: {dup_err}"
        );

        stop_conversation_command(&controller);
        let ended = ended_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("ended event received after stop");
        assert_eq!(
            ended,
            VoiceEndedPayload { error: None },
            "clean stop emits null error"
        );
        controller.shutdown();
    }

    #[test]
    fn tauri_config_info_plist_and_capabilities_match_requirements() {
        let conf: Value = serde_json::from_str(include_str!("../tauri.conf.json"))
            .expect("parse tauri.conf.json");
        assert_eq!(
            conf.get("identifier").and_then(Value::as_str),
            Some("com.jasonweddington.voice-agent"),
            "bundle identifier matches spec"
        );

        let windows = conf
            .get("app")
            .and_then(|app| app.get("windows"))
            .and_then(Value::as_array)
            .expect("app.windows array");
        assert_eq!(windows.len(), 1, "exactly one main window configured");
        let win = &windows[0];
        assert_eq!(win.get("width").and_then(Value::as_u64), Some(668), "width");
        assert_eq!(
            win.get("height").and_then(Value::as_u64),
            Some(760),
            "height"
        );
        assert_eq!(
            win.get("minWidth").and_then(Value::as_u64),
            Some(400),
            "minWidth"
        );
        assert_eq!(
            win.get("minHeight").and_then(Value::as_u64),
            Some(500),
            "minHeight"
        );
        assert_eq!(
            win.get("titleBarStyle").and_then(Value::as_str),
            Some("Overlay"),
            "overlay title bar for native traffic lights"
        );
        assert_eq!(
            win.get("hiddenTitle").and_then(Value::as_bool),
            Some(true),
            "hiddenTitle enabled"
        );
        assert_eq!(
            win.get("resizable").and_then(Value::as_bool),
            Some(true),
            "resizable enabled for native full screen"
        );

        let resources = conf
            .get("bundle")
            .and_then(|bundle| bundle.get("resources"))
            .and_then(Value::as_object)
            .expect("bundle.resources object");
        assert_eq!(
            resources
                .get("../../../scripts/tts-worker.py")
                .and_then(Value::as_str),
            Some("scripts/tts-worker.py"),
            "tts-worker.py resource mapping"
        );
        let worker_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../scripts/tts-worker.py");
        assert!(
            worker_path.is_file(),
            "bundled source script must exist at {}",
            worker_path.display()
        );

        let info_plist = include_str!("../Info.plist");
        assert!(
            info_plist.contains("<key>NSMicrophoneUsageDescription</key>"),
            "Info.plist declares NSMicrophoneUsageDescription"
        );
        assert!(
            info_plist.contains("<string>") && info_plist.contains("</string>"),
            "Info.plist provides usage description text"
        );

        let capability: Value = serde_json::from_str(include_str!("../capabilities/default.json"))
            .expect("parse capabilities/default.json");
        let permissions: Vec<&str> = capability
            .get("permissions")
            .and_then(Value::as_array)
            .expect("permissions array")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for required in [
            "core:event:default",
            "core:window:allow-is-fullscreen",
            "core:window:allow-start-dragging",
            "dialog:allow-open",
        ] {
            assert!(
                permissions.contains(&required),
                "capability missing required permission {required}: {permissions:?}"
            );
        }
    }
}
