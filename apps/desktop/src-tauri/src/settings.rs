//! Wire settings types matching `apps/desktop/src/lib/types.ts` and bidirectional `CliArgs` mapping.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use voice_engine::{CliArgs, McpCliServer, ThinkLevel};

/// Relative Tauri resource path for the bundled MLX TTS worker script.
pub(crate) const BUNDLED_TTS_SCRIPT_RESOURCE: &str = "scripts/tts-worker.py";

/// Serialized reasoning depth matching `ThinkLevel` in `apps/desktop/src/lib/types.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ThinkLevelWire {
    /// Disable reasoning traces.
    Off,
    /// Low reasoning budget.
    Low,
    /// Medium reasoning budget.
    Medium,
    /// High reasoning budget.
    High,
    /// Maximum reasoning budget.
    Max,
    /// Enable reasoning with model default depth.
    On,
}

impl From<ThinkLevel> for ThinkLevelWire {
    fn from(value: ThinkLevel) -> Self {
        match value {
            ThinkLevel::Off => Self::Off,
            ThinkLevel::Low => Self::Low,
            ThinkLevel::Medium => Self::Medium,
            ThinkLevel::High => Self::High,
            ThinkLevel::Max => Self::Max,
            ThinkLevel::On => Self::On,
        }
    }
}

impl From<ThinkLevelWire> for ThinkLevel {
    fn from(value: ThinkLevelWire) -> Self {
        match value {
            ThinkLevelWire::Off => Self::Off,
            ThinkLevelWire::Low => Self::Low,
            ThinkLevelWire::Medium => Self::Medium,
            ThinkLevelWire::High => Self::High,
            ThinkLevelWire::Max => Self::Max,
            ThinkLevelWire::On => Self::On,
        }
    }
}

/// Streamable HTTP MCP server entry matching `McpServer` in `apps/desktop/src/lib/types.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct McpServer {
    /// Caller-assigned server name.
    pub(crate) name: String,
    /// Streamable HTTP endpoint URL.
    pub(crate) url: String,
}

impl From<&McpCliServer> for McpServer {
    fn from(server: &McpCliServer) -> Self {
        Self {
            name: server.name.clone(),
            url: server.url.clone(),
        }
    }
}

impl From<McpServer> for McpCliServer {
    fn from(server: McpServer) -> Self {
        Self {
            name: server.name,
            url: server.url,
        }
    }
}

/// Frontend settings payload matching `Settings` in `apps/desktop/src/lib/types.ts` field-for-field.
///
/// `tts_script` is intentionally omitted and resolved from the bundled Tauri resource instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Settings {
    /// MLX TTS model identifier or preset repository ID.
    pub(crate) tts_model: String,
    /// Optional TTS voice preset identifier.
    pub(crate) tts_voice: Option<String>,
    /// Optional TTS delivery/style instruction prompt.
    pub(crate) tts_instruct: Option<String>,
    /// Ollama model tag.
    pub(crate) ollama_model: String,
    /// Reasoning depth sent via Ollama's `think` parameter.
    pub(crate) think: ThinkLevelWire,
    /// Optional workspace root for read-only local tools.
    pub(crate) workspace: Option<String>,
    /// Disable default cwd read-only workspace tools under Talos.
    pub(crate) no_workspace: bool,
    /// Optional project context file appended to the system prompt.
    pub(crate) context_file: Option<String>,
    /// Optional custom base system prompt replacing the built-in prompt.
    pub(crate) system_prompt: Option<String>,
    /// Optional explicit Ollama context window size.
    pub(crate) num_ctx: Option<u32>,
    /// Base HTTP URL of the local Ollama server.
    pub(crate) ollama_url: String,
    /// Optional path to a custom vocabulary/pronunciation JSON file.
    pub(crate) vocab_path: Option<String>,
    /// Optional path to a Streamable HTTP MCP JSON configuration file.
    pub(crate) mcp_config: Option<String>,
    /// Inline Streamable HTTP MCP servers.
    pub(crate) mcp_servers: Vec<McpServer>,
    /// Disable persistent live session logging.
    pub(crate) no_log: bool,
    /// Base directory for live session logs.
    pub(crate) log_dir: String,
    /// Optional SQLite database path for Talos session continuity.
    pub(crate) session_db: Option<String>,
    /// Talos session identifier.
    pub(crate) session_id: String,
}

/// Resolves `CliArgs.tts_script` to the bundled resource file when it exists,
/// falling back to `CliArgs::default().tts_script`.
pub(crate) fn resolve_tts_script(candidate: Option<&Path>) -> PathBuf {
    if let Some(path) = candidate
        && path.is_file()
    {
        return path.to_path_buf();
    }
    CliArgs::default().tts_script
}

impl Settings {
    /// Returns stock engine defaults mapped from [`CliArgs::default`].
    pub(crate) fn default_from_engine() -> Self {
        Self::from_cli_args(&CliArgs::default())
    }

    /// Maps a [`CliArgs`] configuration to the frontend wire [`Settings`] shape.
    pub(crate) fn from_cli_args(args: &CliArgs) -> Self {
        Self {
            tts_model: args.tts_model.clone(),
            tts_voice: args.tts_voice.clone(),
            tts_instruct: args.tts_instruct.clone(),
            ollama_model: args.ollama_model.clone(),
            think: ThinkLevelWire::from(args.think),
            workspace: args
                .workspace
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            no_workspace: args.no_workspace,
            context_file: args
                .context_file
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            system_prompt: args.system_prompt.clone(),
            num_ctx: args.num_ctx,
            ollama_url: args.ollama_url.clone(),
            vocab_path: args
                .vocab_path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            mcp_config: args
                .mcp_config
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            mcp_servers: args.mcp_servers.iter().map(McpServer::from).collect(),
            no_log: args.no_log,
            log_dir: args.log_dir.to_string_lossy().into_owned(),
            session_db: args
                .session_db
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            session_id: args.session_id.clone(),
        }
    }

    /// Converts frontend [`Settings`] into [`CliArgs`], resolving `tts_script`
    /// from `bundled_tts_script` when present on disk.
    pub(crate) fn to_cli_args(&self, bundled_tts_script: Option<&Path>) -> CliArgs {
        CliArgs {
            tts_model: self.tts_model.clone(),
            tts_voice: self.tts_voice.clone(),
            tts_instruct: self.tts_instruct.clone(),
            ollama_model: self.ollama_model.clone(),
            think: ThinkLevel::from(self.think),
            workspace: self.workspace.as_deref().map(PathBuf::from),
            no_workspace: self.no_workspace,
            context_file: self.context_file.as_deref().map(PathBuf::from),
            system_prompt: self.system_prompt.clone(),
            num_ctx: self.num_ctx,
            ollama_url: self.ollama_url.clone(),
            vocab_path: self.vocab_path.as_deref().map(PathBuf::from),
            mcp_config: self.mcp_config.as_deref().map(PathBuf::from),
            mcp_servers: self
                .mcp_servers
                .iter()
                .cloned()
                .map(McpCliServer::from)
                .collect(),
            no_log: self.no_log,
            log_dir: PathBuf::from(&self.log_dir),
            session_db: self.session_db.as_deref().map(PathBuf::from),
            session_id: self.session_id.clone(),
            tts_script: resolve_tts_script(bundled_tts_script),
            ..CliArgs::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;

    use serde_json::Value;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn default_settings_matches_cli_args_default_and_exact_wire_keys() {
        let cli_defaults = CliArgs::default();
        let settings = Settings::default_from_engine();

        assert_eq!(
            settings,
            Settings::from_cli_args(&cli_defaults),
            "default_from_engine must match CliArgs::default()"
        );

        let json = serde_json::to_value(&settings).expect("serialize Settings to JSON");
        let obj = json.as_object().expect("Settings must serialize as object");
        let actual_keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
        let expected_keys: BTreeSet<&str> = [
            "tts_model",
            "tts_voice",
            "tts_instruct",
            "ollama_model",
            "think",
            "workspace",
            "no_workspace",
            "context_file",
            "system_prompt",
            "num_ctx",
            "ollama_url",
            "vocab_path",
            "mcp_config",
            "mcp_servers",
            "no_log",
            "log_dir",
            "session_db",
            "session_id",
        ]
        .into_iter()
        .collect();

        assert_eq!(
            actual_keys, expected_keys,
            "Settings JSON keys must match apps/desktop/src/lib/types.ts 1:1"
        );
        assert!(
            !actual_keys.contains("tts_script"),
            "tts_script must not appear in Settings"
        );
    }

    #[test]
    fn think_level_wire_round_trips_all_variants() {
        let cases = [
            (ThinkLevel::Off, ThinkLevelWire::Off, "off"),
            (ThinkLevel::Low, ThinkLevelWire::Low, "low"),
            (ThinkLevel::Medium, ThinkLevelWire::Medium, "medium"),
            (ThinkLevel::High, ThinkLevelWire::High, "high"),
            (ThinkLevel::Max, ThinkLevelWire::Max, "max"),
            (ThinkLevel::On, ThinkLevelWire::On, "on"),
        ];

        for (engine_val, wire_val, expected_str) in cases {
            assert_eq!(
                ThinkLevelWire::from(engine_val),
                wire_val,
                "engine -> wire mapping for {expected_str}"
            );
            assert_eq!(
                ThinkLevel::from(wire_val),
                engine_val,
                "wire -> engine mapping for {expected_str}"
            );
            let encoded = serde_json::to_string(&wire_val).expect("serialize ThinkLevelWire");
            assert_eq!(
                encoded,
                format!("\"{expected_str}\""),
                "JSON spelling for {expected_str}"
            );
        }
    }

    fn sample_non_default_settings() -> Settings {
        Settings {
            tts_model: "mlx-community/custom-tts".to_owned(),
            tts_voice: Some("vivian".to_owned()),
            tts_instruct: Some("Speak calmly and concisely.".to_owned()),
            ollama_model: "qwen4:custom".to_owned(),
            think: ThinkLevelWire::High,
            workspace: Some("/tmp/my-workspace".to_owned()),
            no_workspace: true,
            context_file: Some("/tmp/my-workspace/CONTEXT.md".to_owned()),
            system_prompt: Some("You are a test assistant.".to_owned()),
            num_ctx: Some(16_384),
            ollama_url: "http://127.0.0.1:22434".to_owned(),
            vocab_path: Some("/tmp/vocab.json".to_owned()),
            mcp_config: Some("/tmp/mcp.json".to_owned()),
            mcp_servers: vec![
                McpServer {
                    name: "home".to_owned(),
                    url: "http://127.0.0.1:9001/mcp".to_owned(),
                },
                McpServer {
                    name: "notes".to_owned(),
                    url: "https://notes.example/mcp".to_owned(),
                },
            ],
            no_log: true,
            log_dir: "/tmp/sessions".to_owned(),
            session_db: Some("/tmp/sessions/talos.db".to_owned()),
            session_id: "desktop-test".to_owned(),
        }
    }

    #[test]
    fn all_settings_fields_round_trip_through_cli_args() {
        let input = sample_non_default_settings();

        let cli_args = input.to_cli_args(None);
        assert_eq!(
            cli_args.tts_model, "mlx-community/custom-tts",
            "tts_model mapped"
        );
        assert_eq!(
            cli_args.tts_voice.as_deref(),
            Some("vivian"),
            "tts_voice mapped"
        );
        assert_eq!(
            cli_args.tts_instruct.as_deref(),
            Some("Speak calmly and concisely."),
            "tts_instruct mapped"
        );
        assert_eq!(cli_args.ollama_model, "qwen4:custom", "ollama_model mapped");
        assert_eq!(cli_args.think, ThinkLevel::High, "think mapped");
        assert_eq!(
            cli_args.workspace,
            Some(PathBuf::from("/tmp/my-workspace")),
            "workspace mapped"
        );
        assert!(cli_args.no_workspace, "no_workspace mapped");
        assert_eq!(
            cli_args.context_file,
            Some(PathBuf::from("/tmp/my-workspace/CONTEXT.md")),
            "context_file mapped"
        );
        assert_eq!(
            cli_args.system_prompt.as_deref(),
            Some("You are a test assistant."),
            "system_prompt mapped"
        );
        assert_eq!(cli_args.num_ctx, Some(16_384), "num_ctx mapped");
        assert_eq!(
            cli_args.ollama_url, "http://127.0.0.1:22434",
            "ollama_url mapped"
        );
        assert_eq!(
            cli_args.vocab_path,
            Some(PathBuf::from("/tmp/vocab.json")),
            "vocab_path mapped"
        );
        assert_eq!(
            cli_args.mcp_config,
            Some(PathBuf::from("/tmp/mcp.json")),
            "mcp_config mapped"
        );
        assert_eq!(
            cli_args.mcp_servers,
            vec![
                McpCliServer {
                    name: "home".to_owned(),
                    url: "http://127.0.0.1:9001/mcp".to_owned(),
                },
                McpCliServer {
                    name: "notes".to_owned(),
                    url: "https://notes.example/mcp".to_owned(),
                },
            ],
            "mcp_servers mapped"
        );
        assert!(cli_args.no_log, "no_log mapped");
        assert_eq!(
            cli_args.log_dir,
            PathBuf::from("/tmp/sessions"),
            "log_dir mapped"
        );
        assert_eq!(
            cli_args.session_db,
            Some(PathBuf::from("/tmp/sessions/talos.db")),
            "session_db mapped"
        );
        assert_eq!(cli_args.session_id, "desktop-test", "session_id mapped");

        let round_tripped = Settings::from_cli_args(&cli_args);
        assert_eq!(
            round_tripped, input,
            "Settings -> CliArgs -> Settings must preserve all 18 fields"
        );

        let serialized = serde_json::to_string(&input).expect("serialize full Settings");
        let parsed: Value = serde_json::from_str(&serialized).expect("parse Settings JSON");
        let deserialized: Settings =
            serde_json::from_value(parsed).expect("deserialize Settings JSON");
        assert_eq!(deserialized, input, "JSON round-trip preserves Settings");
    }

    #[test]
    fn tts_script_resolves_bundled_resource_when_present_and_falls_back_when_absent() {
        let dir = tempdir().expect("create tempdir");
        let bundled = dir.path().join("scripts").join("tts-worker.py");
        fs::create_dir_all(bundled.parent().expect("parent dir")).expect("create scripts dir");
        fs::write(&bundled, "# worker\n").expect("write bundled script");

        let default_script = CliArgs::default().tts_script;
        let settings = Settings::default_from_engine();

        assert_eq!(
            resolve_tts_script(Some(&bundled)),
            bundled,
            "existing bundled resource must be selected"
        );
        assert_eq!(
            settings.to_cli_args(Some(&bundled)).tts_script,
            bundled,
            "to_cli_args must use existing bundled resource"
        );

        let missing = dir.path().join("does-not-exist").join("tts-worker.py");
        assert_eq!(
            resolve_tts_script(Some(&missing)),
            default_script,
            "missing resource path must fall back to CliArgs::default().tts_script"
        );
        assert_eq!(
            settings.to_cli_args(Some(&missing)).tts_script,
            default_script,
            "to_cli_args must fall back when resource path is missing"
        );
        assert_eq!(
            resolve_tts_script(None),
            default_script,
            "None resource path must fall back to CliArgs::default().tts_script"
        );
    }
}
