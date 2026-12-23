//! Tauri 2 desktop shell linking `voice-engine` in-process and bridging it to the Svelte frontend.

mod keychain;
mod recognizer;
mod session;
mod settings;
mod updater;

use std::io::Write;
use std::process::ExitCode;
use std::sync::Arc;

use tauri::{AppHandle, Emitter, Manager, RunEvent, State};

use crate::recognizer::{AlignerDownloads, RecognizerDownloads};
use crate::session::{
    EVENT_VOICE_ENDED, EVENT_VOICE_LEVEL, EVENT_VOICE_MCP_UNAVAILABLE, EVENT_VOICE_PHRASE,
    EVENT_VOICE_STATE, EVENT_VOICE_WORD, EventEmitter, SessionController, VoiceEndedPayload,
    VoiceLevelPayload, VoiceMcpUnavailablePayload, VoicePhrasePayload, VoiceStatePayload,
    VoiceWordPayload,
};
use crate::settings::Settings;

struct TauriEventEmitter(AppHandle);

impl EventEmitter for TauriEventEmitter {
    fn emit_mcp_unavailable(&self, payload: VoiceMcpUnavailablePayload) {
        drop(self.0.emit(EVENT_VOICE_MCP_UNAVAILABLE, payload));
    }

    fn emit_word(&self, payload: VoiceWordPayload) {
        drop(self.0.emit(EVENT_VOICE_WORD, payload));
    }

    fn emit_phrase(&self, payload: VoicePhrasePayload) {
        drop(self.0.emit(EVENT_VOICE_PHRASE, payload));
    }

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

#[cfg(test)]
fn start_conversation_command(
    controller: &SessionController,
    settings: &Settings,
    emitter: Arc<dyn EventEmitter>,
) -> Result<(), String> {
    controller.start(settings.to_cli_args(), emitter)
}

fn stop_conversation_command(controller: &SessionController) {
    controller.stop();
}

#[tauri::command]
fn default_settings() -> Settings {
    default_settings_command()
}

/// One local speech checkpoint folder, as the Speech model picker lists it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct TtsCheckpointEntry {
    name: String,
    path: String,
}

fn list_tts_checkpoints_in(dir: &std::path::Path) -> Vec<TtsCheckpointEntry> {
    voice_engine::list_tts_checkpoints(dir)
        .into_iter()
        .map(|checkpoint| TtsCheckpointEntry {
            name: checkpoint.name,
            path: checkpoint.path.to_string_lossy().into_owned(),
        })
        .collect()
}

#[tauri::command]
fn list_tts_checkpoints() -> Vec<TtsCheckpointEntry> {
    list_tts_checkpoints_in(&voice_engine::CliArgs::default().model_dir)
}

#[tauri::command]
async fn list_ollama_models(url: String) -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        voice_engine::list_chat_models(&url).map_err(|err| err.to_string())
    })
    .await
    .map_err(|err| err.to_string())?
}

fn settings_path(app: &AppHandle) -> Result<std::path::PathBuf, String> {
    app.path()
        .app_config_dir()
        .map(|dir| dir.join("settings.json"))
        .map_err(|err| format!("cannot resolve the app config folder: {err}"))
}

#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri command handler signature requires owned AppHandle"
)]
fn load_settings(app: AppHandle) -> Settings {
    match settings_path(&app) {
        Ok(path) => settings::load_from(&path),
        Err(err) => {
            drop(writeln!(
                std::io::stderr(),
                "warning: {err}; using defaults"
            ));
            Settings::default_from_engine()
        }
    }
}

#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri command handler signature requires owned AppHandle and deserialized Settings"
)]
fn save_settings(app: AppHandle, settings: Settings) -> Result<(), String> {
    settings::save_to(&settings_path(&app)?, &settings)
        .map_err(|err| format!("cannot save settings: {err}"))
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
    use settings::{ModeWire, ProviderWire};
    use voice_engine::{AnthropicProviderConfig, TalosProvider};

    let emitter: Arc<dyn EventEmitter> = Arc::new(TauriEventEmitter(app));

    let provider = if settings.mode == ModeWire::Converse
        && settings.provider == ProviderWire::Claude
    {
        if settings.claude_model.trim().is_empty() {
            return Err("Enter a Claude model ID.".to_owned());
        }
        let api_key = keychain::read_key()?.ok_or("Paste an Anthropic API key to use Claude.")?;
        TalosProvider::Anthropic(AnthropicProviderConfig {
            model: settings.claude_model.clone(),
            effort: settings.effort.into(),
            api_key,
        })
    } else {
        TalosProvider::Ollama
    };
    let args = settings.to_cli_args();
    let aligner_model_dir =
        (!args.translate && settings.show_captions && settings.highlight_spoken_words)
            .then(|| voice_engine::aligner_model_dir(&args.model_dir));
    controller.start_with_provider(args, provider, emitter, aligner_model_dir)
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
    if updater::reopen_after_update_if_needed() {
        return ExitCode::SUCCESS;
    }

    let app = match tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(SessionController::new_production())
        .manage(RecognizerDownloads::default())
        .manage(AlignerDownloads::default())
        .setup(|app| {
            updater::start(app.handle());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            default_settings,
            load_settings,
            save_settings,
            list_tts_checkpoints,
            list_ollama_models,
            recognizer::aligner_download_size,
            recognizer::download_aligner,
            recognizer::cancel_aligner_download,
            recognizer::recognizer_download_size,
            recognizer::download_recognizer,
            recognizer::cancel_recognizer_download,
            start_conversation,
            keychain::has_anthropic_api_key,
            keychain::paste_anthropic_api_key,
            keychain::remove_anthropic_api_key,
            stop_conversation,
            updater::updater_state,
            updater::updater_act,
            updater::updater_set_auto_check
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
        if let RunEvent::ExitRequested { api, .. } = &event {
            // An ordinary Quit never installs a staged update: the updater cancels the Sparkle
            // session first, and keeps the app open until that is confirmed.
            if updater::request_ordinary_quit(app_handle) {
                app_handle.state::<SessionController>().shutdown();
            } else {
                api.prevent_exit();
            }
        } else if matches!(event, RunEvent::Exit) {
            updater::shutdown(app_handle);
            app_handle.state::<AlignerDownloads>().0.shutdown();
            app_handle.state::<RecognizerDownloads>().shutdown();
            app_handle.state::<SessionController>().shutdown();
        }
    });
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    #[test]
    fn checkpoint_list_serializes_name_and_path_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("my-checkpoint");
        for file in [
            "config.json",
            "generation_config.json",
            "vocab.json",
            "merges.txt",
            "model.safetensors",
            "speech_tokenizer/config.json",
            "speech_tokenizer/model.safetensors",
        ] {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
            std::fs::write(path, b"x").expect("file");
        }
        std::fs::create_dir_all(dir.path().join("incomplete")).expect("incomplete");
        let value = serde_json::to_value(list_tts_checkpoints_in(dir.path())).expect("json");
        assert_eq!(
            value,
            serde_json::json!([{ "name": "my-checkpoint", "path": root.to_string_lossy() }])
        );
    }

    use std::sync::{Condvar, Mutex, mpsc};
    use std::time::Duration;

    use serde_json::Value;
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
        fn emit_mcp_unavailable(&self, _payload: VoiceMcpUnavailablePayload) {}

        fn emit_state(&self, _payload: VoiceStatePayload) {}
        fn emit_phrase(&self, _payload: VoicePhrasePayload) {}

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
            _provider: voice_engine::TalosProvider,
            _observer: Arc<BridgeObserver>,
        ) -> Result<Box<dyn RunningSession>, voice_core::ports::PortError> {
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

        let (captured_tx, captured_rx) = mpsc::channel();
        let controller = SessionController::with_starter(Arc::new(CapturingStarter {
            captured_tx: Mutex::new(captured_tx),
        }));

        // Idle stop is a safe no-op.
        stop_conversation_command(&controller);

        let (emitter, ended_rx) = TestEmitter::channel();
        let first_emitter: Arc<dyn EventEmitter> = Arc::<TestEmitter>::clone(&emitter);
        start_conversation_command(&controller, &defaults, first_emitter)
            .expect("start_conversation_command succeeds");

        let received_args = captured_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("starter received CliArgs");
        let default_args = CliArgs::default();
        assert_eq!(received_args.tts_model, default_args.tts_model);
        assert_eq!(received_args.tts_voice, default_args.tts_voice);
        assert_eq!(received_args.tts_instruct, default_args.tts_instruct);

        let dup_err = start_conversation_command(&controller, &defaults, emitter)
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
            VoiceEndedPayload {
                error: None,
                reason: None
            },
            "clean stop emits null error"
        );
        controller.shutdown();
    }

    fn assert_macos_bundle_files(conf: &Value) {
        let files = conf
            .pointer("/bundle/macOS/files")
            .expect("bundle.macOS.files");
        for (dest, source) in [
            (
                "Resources/mlx.metallib",
                "../target/mlx-metallib/Resources/mlx.metallib",
            ),
            ("MacOS", "../target/mlx-metallib/MacOS"),
            (
                "Resources/IPADIC-NOTICE.txt",
                "../../../crates/voice-engine/assets/IPADIC-NOTICE.txt",
            ),
        ] {
            assert_eq!(
                files.get(dest).and_then(Value::as_str),
                Some(source),
                "bundle.macOS.files entry {dest}"
            );
        }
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

        assert_eq!(
            conf.pointer("/build/beforeBundleCommand")
                .and_then(Value::as_str),
            Some(
                "bash ../../scripts/mlx-metallib.sh stage target/release/voice-agent-desktop target/mlx-metallib"
            ),
            "the bundle step stages MLX's Metal library"
        );
        assert_macos_bundle_files(&conf);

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
