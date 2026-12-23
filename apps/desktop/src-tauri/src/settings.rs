//! Wire settings types matching `apps/desktop/src/lib/types.ts` and bidirectional `CliArgs` mapping.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use voice_core::Language;
use voice_engine::{CliArgs, McpCliServer, ThinkLevel};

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

/// Session mode matching `Mode` in `apps/desktop/src/lib/types.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ModeWire {
    /// The agent answers what the user says.
    Converse,
    /// The agent only says what the user said, in the output language.
    Translate,
}

/// Serializes a [`Language`] as its English name.
mod language_name {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};
    use voice_core::Language;

    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's `with` attribute passes the field by reference"
    )]
    pub(super) fn serialize<S: Serializer>(
        language: &Language,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(language.english_name())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Language, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

/// Serializes an optional [`Language`] as its English name or `null`.
mod optional_language_name {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};
    use voice_core::Language;

    #[expect(
        clippy::ref_option,
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's `with` attribute passes the field by reference"
    )]
    pub(super) fn serialize<S: Serializer>(
        language: &Option<Language>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match language {
            Some(language) => serializer.serialize_some(language.english_name()),
            None => serializer.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Language>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .map(|name| name.parse().map_err(D::Error::custom))
            .transpose()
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ProviderWire {
    Ollama,
    Claude,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum EffortWire {
    Low,
    Medium,
    High,
    Max,
}

impl From<EffortWire> for voice_engine::Effort {
    fn from(value: EffortWire) -> Self {
        match value {
            EffortWire::Low => Self::Low,
            EffortWire::Medium => Self::Medium,
            EffortWire::High => Self::High,
            EffortWire::Max => Self::Max,
        }
    }
}

/// Frontend settings payload matching `Settings` in `apps/desktop/src/lib/types.ts` field-for-field.
///
/// Deserialization fills any missing key from [`Settings::default_from_engine`], so a file saved by
/// an older version still loads; an explicit JSON `null` on an optional field stays `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent checkboxes use boolean values in the settings wire format"
)]
#[serde(default = "Settings::default_from_engine")]
pub(crate) struct Settings {
    /// MLX TTS model identifier or preset repository ID.
    pub(crate) tts_model: String,
    /// Optional TTS voice preset identifier.
    pub(crate) tts_voice: Option<String>,
    /// Optional TTS delivery/style instruction prompt.
    pub(crate) tts_instruct: Option<String>,
    /// Displays spoken agent phrases in the desktop conversation.
    pub(crate) show_captions: bool,
    /// Highlights words as they are spoken in Converse captions.
    pub(crate) highlight_spoken_words: bool,
    /// Displays hiragana above the kanji in desktop captions.
    pub(crate) show_furigana: bool,
    pub(crate) provider: ProviderWire,
    pub(crate) claude_model: String,
    pub(crate) effort: EffortWire,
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
    /// Whether the agent converses or translates.
    pub(crate) mode: ModeWire,
    /// Language the person speaks.
    #[serde(with = "language_name")]
    pub(crate) input_language: Language,
    /// Second language the person may speak in Converse; kept but unused in Translate.
    #[serde(with = "optional_language_name")]
    pub(crate) second_input_language: Option<Language>,
    /// Language the agent speaks; in Translate, the language translated into.
    #[serde(with = "language_name")]
    pub(crate) output_language: Language,
    /// How long a pause must last before it ends a turn, in milliseconds.
    pub(crate) end_of_turn_pause_ms: u32,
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
            show_captions: false,
            highlight_spoken_words: false,
            show_furigana: false,
            provider: ProviderWire::Ollama,
            claude_model: "claude-sonnet-5-6".to_owned(),
            effort: EffortWire::Low,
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
            mode: if args.translate {
                ModeWire::Translate
            } else {
                ModeWire::Converse
            },
            input_language: args.input_language,
            second_input_language: args.second_input_language,
            output_language: args.output_language,
            end_of_turn_pause_ms: args.end_of_turn_pause_ms,
        }
    }

    /// Converts frontend settings into engine arguments.
    pub(crate) fn to_cli_args(&self) -> CliArgs {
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
            translate: self.mode == ModeWire::Translate,
            input_language: self.input_language,
            // The engine refuses a second language together with translation.
            second_input_language: self
                .second_input_language
                .filter(|_| self.mode == ModeWire::Converse),
            output_language: self.output_language,
            end_of_turn_pause_ms: self.end_of_turn_pause_ms,
            ..CliArgs::default()
        }
    }
}

/// Loads settings from `path`. A missing file returns the engine defaults; an unreadable or
/// corrupt file also returns the defaults, logs a warning, and is left untouched.
pub(crate) fn load_from(path: &Path) -> Settings {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Settings::default_from_engine();
        }
        Err(err) => {
            drop(writeln!(
                std::io::stderr(),
                "warning: cannot read settings file {}: {err}; using defaults",
                path.display()
            ));
            return Settings::default_from_engine();
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(settings) => settings,
        Err(err) => {
            drop(writeln!(
                std::io::stderr(),
                "warning: corrupt settings file {}: {err}; using defaults",
                path.display()
            ));
            Settings::default_from_engine()
        }
    }
}

/// Saves settings to `path` atomically: creates the parent directory, writes a temp file in the
/// same directory, then renames it over the target.
pub(crate) fn save_to(path: &Path, settings: &Settings) -> std::io::Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    let dir = parent.unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let json = serde_json::to_vec_pretty(settings).map_err(std::io::Error::other)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&json)?;
    tmp.as_file().sync_all()?;
    drop(tmp.persist(path).map_err(|err| err.error)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::Value;
    use voice_engine::{ProductionLlmConfig, build_live_config};

    use super::*;

    #[test]
    fn show_captions_defaults_off_and_is_persisted() {
        let dir = tempfile::tempdir().expect("settings temp directory");
        let path = dir.path().join("settings.json");
        assert!(!Settings::default_from_engine().show_captions);

        let expected = sample_non_default_settings();
        let mut legacy = serde_json::to_value(&expected).expect("encode settings");
        assert_eq!(
            legacy
                .as_object_mut()
                .expect("settings object")
                .remove("show_captions"),
            Some(Value::Bool(false))
        );
        std::fs::write(&path, legacy.to_string()).expect("write legacy settings");
        assert_eq!(load_from(&path), expected);

        let enabled = Settings {
            show_captions: true,
            ..expected
        };
        save_to(&path, &enabled).expect("save settings");
        assert_eq!(load_from(&path), enabled);
    }

    #[test]
    fn show_furigana_defaults_off_and_is_persisted() {
        let dir = tempfile::tempdir().expect("settings temp directory");
        let path = dir.path().join("settings.json");
        assert!(!Settings::default_from_engine().show_furigana);

        let expected = sample_non_default_settings();
        let mut legacy = serde_json::to_value(&expected).expect("encode settings");
        assert_eq!(
            legacy
                .as_object_mut()
                .expect("settings object")
                .remove("show_furigana"),
            Some(Value::Bool(false))
        );
        std::fs::write(&path, legacy.to_string()).expect("write legacy settings");
        assert_eq!(load_from(&path), expected);

        let enabled = Settings {
            show_furigana: true,
            ..expected.clone()
        };
        save_to(&path, &enabled).expect("save settings");
        assert_eq!(load_from(&path), enabled);
        save_to(&path, &expected).expect("save disabled settings");
        assert_eq!(load_from(&path), expected);
    }

    #[test]
    fn highlight_spoken_words_defaults_off_and_is_persisted() {
        let dir = tempfile::tempdir().expect("settings temp directory");
        let path = dir.path().join("settings.json");
        assert!(!Settings::default_from_engine().highlight_spoken_words);

        let expected = sample_non_default_settings();
        let mut legacy = serde_json::to_value(&expected).expect("encode settings");
        assert_eq!(
            legacy
                .as_object_mut()
                .expect("settings object")
                .remove("highlight_spoken_words"),
            Some(Value::Bool(false))
        );
        std::fs::write(&path, legacy.to_string()).expect("write legacy settings");
        assert_eq!(load_from(&path), expected);

        let enabled = Settings {
            highlight_spoken_words: true,
            ..expected.clone()
        };
        save_to(&path, &enabled).expect("save settings");
        assert_eq!(load_from(&path), enabled);
        save_to(&path, &expected).expect("save disabled settings");
        assert_eq!(load_from(&path), expected);
    }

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
            "show_captions",
            "highlight_spoken_words",
            "show_furigana",
            "provider",
            "claude_model",
            "effort",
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
            "mode",
            "input_language",
            "second_input_language",
            "output_language",
            "end_of_turn_pause_ms",
        ]
        .into_iter()
        .collect();

        assert_eq!(
            actual_keys, expected_keys,
            "Settings JSON keys must match apps/desktop/src/lib/types.ts 1:1"
        );
    }

    #[test]
    fn provider_fields_default_for_legacy_settings_and_keep_custom_model_verbatim() {
        let legacy: Settings = serde_json::from_str("{}").expect("read legacy settings");
        assert_eq!(legacy.provider, ProviderWire::Ollama);
        assert_eq!(legacy.claude_model, "claude-sonnet-5-6");
        assert_eq!(legacy.effort, EffortWire::Low);
        let custom: Settings = serde_json::from_str(
            r#"{"provider":"claude","claude_model":"  next-model  ","effort":"max"}"#,
        )
        .expect("read custom settings");
        let encoded = serde_json::to_string(&custom).expect("write custom settings");
        let decoded: Settings = serde_json::from_str(&encoded).expect("reload custom settings");
        assert_eq!(decoded, custom);
        assert_eq!(decoded.claude_model, "  next-model  ");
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
            show_captions: false,
            highlight_spoken_words: false,
            show_furigana: false,
            tts_instruct: Some("Speak calmly and concisely.".to_owned()),
            provider: ProviderWire::Claude,
            claude_model: "future-model-id".to_owned(),
            effort: EffortWire::High,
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
            mode: ModeWire::Translate,
            input_language: Language::German,
            second_input_language: None,
            output_language: Language::Japanese,
            end_of_turn_pause_ms: 1000,
        }
    }

    #[test]
    fn maps_settings_to_desktop_cli_args() {
        let input = sample_non_default_settings();

        let cli_args = input.to_cli_args();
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
        assert!(cli_args.translate, "mode mapped");
        assert_eq!(
            cli_args.input_language,
            Language::German,
            "input_language mapped"
        );
        assert_eq!(
            cli_args.output_language,
            Language::Japanese,
            "output_language mapped"
        );

        assert_eq!(
            cli_args.end_of_turn_pause_ms, 1000,
            "end_of_turn_pause_ms mapped"
        );
    }

    #[test]
    fn engine_fields_round_trip_through_cli_args() {
        let input = sample_non_default_settings();
        let round_tripped = Settings::from_cli_args(&input.to_cli_args());
        let defaults = Settings::default_from_engine();
        let expected_engine_fields = Settings {
            provider: defaults.provider,
            claude_model: defaults.claude_model,
            effort: defaults.effort,
            ..input
        };
        assert_eq!(
            round_tripped, expected_engine_fields,
            "Settings -> CliArgs -> Settings preserves the fields carried by the desktop CLI adapter"
        );
    }

    #[test]
    fn all_settings_fields_round_trip_through_json() {
        let input = sample_non_default_settings();
        let serialized = serde_json::to_string(&input).expect("serialize full Settings");
        let parsed: Value = serde_json::from_str(&serialized).expect("parse Settings JSON");
        let deserialized: Settings =
            serde_json::from_value(parsed).expect("deserialize Settings JSON");
        assert_eq!(deserialized, input, "JSON round-trip preserves Settings");
    }
    fn non_default_settings() -> Settings {
        let mut settings = Settings::default_from_engine();
        settings.tts_model = "my-finetune".to_owned();
        settings.system_prompt = Some("Be brief.".to_owned());
        settings.num_ctx = Some(8192);
        settings.think = ThinkLevelWire::High;
        settings.mode = ModeWire::Translate;
        settings.output_language = Language::Japanese;
        settings.mcp_servers = vec![McpServer {
            name: "a".to_owned(),
            url: "http://localhost:1/mcp".to_owned(),
        }];
        settings
    }

    #[test]
    fn save_then_load_round_trips_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("settings.json");
        let settings = non_default_settings();
        save_to(&path, &settings).expect("save");
        assert_eq!(load_from(&path), settings);
        let names: Vec<_> = std::fs::read_dir(path.parent().expect("parent"))
            .expect("read_dir")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("settings.json")]);
    }

    #[test]
    fn missing_file_loads_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            load_from(&dir.path().join("settings.json")),
            Settings::default_from_engine()
        );
    }

    #[test]
    fn partial_file_fills_missing_keys_from_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"tts_model":"x","system_prompt":"hi"}"#).expect("write");
        let mut expected = Settings::default_from_engine();
        expected.tts_model = "x".to_owned();
        expected.system_prompt = Some("hi".to_owned());
        assert_eq!(load_from(&path), expected);
    }

    #[test]
    fn explicit_null_loads_as_none_not_engine_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"system_prompt":null,"num_ctx":null}"#).expect("write");
        let loaded = load_from(&path);
        assert_eq!(loaded.system_prompt, None);
        assert_eq!(loaded.num_ctx, None);
    }

    #[test]
    fn corrupt_file_loads_defaults_and_is_left_untouched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        for bytes in [&b"{not json"[..], &br#"{"no_log":"yes"}"#[..]] {
            std::fs::write(&path, bytes).expect("write");
            assert_eq!(load_from(&path), Settings::default_from_engine());
            assert_eq!(std::fs::read(&path).expect("read"), bytes);
        }
    }

    #[test]
    fn file_without_language_keys_loads_as_converse_and_english() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"tts_model":"x","num_ctx":4096}"#).expect("write");
        let loaded = load_from(&path);
        assert_eq!(loaded.mode, ModeWire::Converse);
        assert_eq!(loaded.input_language, Language::English);
        assert_eq!(loaded.output_language, Language::English);
        assert_eq!(loaded.tts_model, "x");
        assert_eq!(loaded.num_ctx, Some(4096));
    }

    #[test]
    fn file_without_the_end_of_turn_pause_loads_it_as_288_and_keeps_the_rest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"tts_model":"x","num_ctx":4096}"#).expect("write");
        let loaded = load_from(&path);
        assert_eq!(loaded.end_of_turn_pause_ms, 288);
        assert_eq!(loaded.tts_model, "x");
        assert_eq!(loaded.num_ctx, Some(4096));
    }

    #[test]
    fn mode_and_every_language_are_spelled_as_the_frontend_expects() {
        for (mode, spelling) in [
            (ModeWire::Converse, "converse"),
            (ModeWire::Translate, "translate"),
        ] {
            let mut settings = Settings::default_from_engine();
            settings.mode = mode;
            let json = serde_json::to_value(&settings).expect("serialize");
            assert_eq!(json["mode"], spelling);
        }
        for language in Language::ALL {
            let mut settings = Settings::default_from_engine();
            settings.input_language = language;
            settings.output_language = language;
            let json = serde_json::to_value(&settings).expect("serialize");
            assert_eq!(json["input_language"], language.english_name());
            assert_eq!(json["output_language"], language.english_name());
            let back: Settings = serde_json::from_value(json).expect("deserialize");
            assert_eq!(back.input_language, language);
            assert_eq!(back.output_language, language);
        }
        let unknown = serde_json::from_str::<Settings>(r#"{"output_language":"Klingon"}"#);
        assert!(unknown.is_err(), "an unknown language must be rejected");
    }

    #[test]
    fn picker_list_names_every_engine_language() {
        let types = include_str!("../../src/lib/types.ts");
        for language in Language::ALL {
            let quoted = format!("\"{}\"", language.english_name());
            assert!(types.contains(&quoted), "types.ts is missing {quoted}");
        }
    }

    #[test]
    fn converse_settings_build_a_conversation_model_in_the_chosen_language() {
        let mut settings = Settings::default_from_engine();
        settings.output_language = Language::Japanese;
        let config = build_live_config(&settings.to_cli_args()).expect("build");
        assert_eq!(config.output_language, Language::Japanese);
        assert!(!matches!(config.llm, ProductionLlmConfig::Translation(_)));
    }

    #[test]
    fn translate_settings_build_translation_and_ignore_missing_conversation_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        let mut settings = Settings::default_from_engine();
        settings.mode = ModeWire::Translate;
        settings.output_language = Language::Japanese;
        settings.ollama_model = "chosen:model".to_owned();
        settings.context_file = Some(missing("context.md"));
        settings.mcp_config = Some(missing("mcp.json"));
        let config = build_live_config(&settings.to_cli_args()).expect("build");
        assert_eq!(config.output_language, Language::Japanese);
        let ProductionLlmConfig::Translation(translation) = config.llm else {
            panic!("Translate must build the translation model");
        };
        assert_eq!(translation.model, "chosen:model");
    }

    #[test]
    fn japanese_to_english_settings_build_a_translation_session() {
        let mut settings = Settings::default_from_engine();
        settings.mode = ModeWire::Translate;
        settings.input_language = Language::Japanese;
        settings.output_language = Language::English;
        let config = build_live_config(&settings.to_cli_args()).expect("build");
        assert_eq!(config.input_language, Language::Japanese);
        assert_eq!(config.output_language, Language::English);
        assert!(matches!(config.llm, ProductionLlmConfig::Translation(_)));
    }

    #[test]
    fn a_missing_or_null_second_language_loads_as_none_and_keeps_the_rest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        for json in [
            r#"{"tts_model":"x","num_ctx":4096}"#,
            r#"{"tts_model":"x","num_ctx":4096,"second_input_language":null}"#,
        ] {
            std::fs::write(&path, json).expect("write");
            let loaded = load_from(&path);
            assert_eq!(loaded.second_input_language, None);
            assert_eq!(loaded.tts_model, "x");
            assert_eq!(loaded.num_ctx, Some(4096));
        }
    }

    #[test]
    fn a_second_language_saved_in_translate_loads_intact() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        let mut settings = Settings::default_from_engine();
        settings.mode = ModeWire::Translate;
        settings.output_language = Language::French;
        settings.second_input_language = Some(Language::Japanese);
        save_to(&path, &settings).expect("save");
        assert_eq!(load_from(&path), settings);
        let json = serde_json::to_value(&settings).expect("serialize");
        assert_eq!(json["second_input_language"], "Japanese");
        let unknown = serde_json::from_str::<Settings>(r#"{"second_input_language":"Klingon"}"#);
        assert!(unknown.is_err(), "an unknown language must be rejected");
    }

    #[test]
    fn only_converse_settings_give_the_engine_the_second_language() {
        let mut settings = Settings::default_from_engine();
        settings.second_input_language = Some(Language::Japanese);
        let config = build_live_config(&settings.to_cli_args()).expect("build");
        assert_eq!(config.second_input_language, Some(Language::Japanese));

        settings.mode = ModeWire::Translate;
        settings.output_language = Language::French;
        let translating = build_live_config(&settings.to_cli_args()).expect("build");
        assert_eq!(translating.second_input_language, None);
    }
}
