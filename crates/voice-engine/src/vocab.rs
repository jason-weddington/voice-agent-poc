//! Custom ASR/LLM vocabulary hinting and TTS pronunciation lexicon support.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use voice_core::ports::PortError;

/// Default filename checked under `$HOME/.local/share/voice-agent-poc/` when
/// neither `--vocab` nor `VOICE_VOCAB_FILE` is specified.
pub const DEFAULT_VOCAB_FILENAME: &str = "vocab.json";

/// JSON configuration for custom ASR/LLM vocabulary terms and TTS pronunciation overrides.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VocabConfig {
    /// Custom vocabulary terms (proper nouns, acronyms, domain terms) forwarded to ASR and LLM.
    #[serde(default)]
    pub vocabulary: Vec<String>,
    /// Case-insensitive whole-word pronunciation rewrites applied before TTS synthesis.
    #[serde(default)]
    pub pronunciations: BTreeMap<String, String>,
}

impl VocabConfig {
    /// Parses a [`VocabConfig`] from a JSON string.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if `raw` is malformed JSON or contains unknown fields.
    pub fn from_json_str(raw: &str) -> Result<Self, PortError> {
        serde_json::from_str(raw)
            .map_err(|err| PortError::Failed(format!("invalid vocabulary JSON: {err}")))
    }

    /// Loads and parses a required vocabulary JSON file from `path`.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if `path` is missing, unreadable, invalid UTF-8,
    /// malformed JSON, or contains unknown fields.
    pub fn load_from_file(path: impl AsRef<Path>) -> Result<Self, PortError> {
        let path_ref = path.as_ref();
        let raw = fs::read_to_string(path_ref).map_err(|err| {
            PortError::Failed(format!(
                "failed to read vocabulary file {}: {err}",
                path_ref.display()
            ))
        })?;
        Self::from_json_str(&raw).map_err(|err| {
            PortError::Failed(format!(
                "failed to parse vocabulary file {}: {err}",
                path_ref.display()
            ))
        })
    }

    /// Loads and parses an optional default vocabulary JSON file from `path`.
    ///
    /// Returns `Ok(VocabConfig::default())` only when `path` does not exist
    /// ([`io::ErrorKind::NotFound`]). Existing files that are unreadable, malformed,
    /// or contain unknown keys still fail closed.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] on any non-`NotFound` I/O error or parse failure.
    pub fn load_optional_file(path: impl AsRef<Path>) -> Result<Self, PortError> {
        let path_ref = path.as_ref();
        match fs::read_to_string(path_ref) {
            Ok(raw) => Self::from_json_str(&raw).map_err(|err| {
                PortError::Failed(format!(
                    "failed to parse default vocabulary file {}: {err}",
                    path_ref.display()
                ))
            }),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(PortError::Failed(format!(
                "failed to read default vocabulary file {}: {err}",
                path_ref.display()
            ))),
        }
    }

    /// Returns normalized, trimmed, control-stripped, case-insensitively deduplicated
    /// vocabulary terms in first-seen order.
    #[must_use]
    pub fn normalized_vocabulary(&self) -> Vec<String> {
        normalize_vocabulary_terms(&self.vocabulary)
    }

    /// Compiles [`Self::pronunciations`] into a deterministic [`PronunciationLexicon`].
    #[must_use]
    pub fn pronunciation_lexicon(&self) -> PronunciationLexicon {
        PronunciationLexicon::from_map(&self.pronunciations)
    }
}

fn sanitize_term(raw: &str) -> String {
    let stripped: String = raw.chars().filter(|ch| !ch.is_control()).collect();
    stripped.trim().to_owned()
}

/// Normalizes a slice of vocabulary terms by stripping control characters, trimming
/// whitespace, dropping blank entries, and deduplicating case-insensitively while
/// preserving first-seen order and original spelling.
#[must_use]
pub fn normalize_vocabulary_terms(terms: &[String]) -> Vec<String> {
    let mut seen = HashSet::with_capacity(terms.len());
    let mut out = Vec::with_capacity(terms.len());
    for raw in terms {
        let cleaned = sanitize_term(raw);
        if cleaned.is_empty() {
            continue;
        }
        let key = cleaned.to_lowercase();
        if seen.insert(key) {
            out.push(cleaned);
        }
    }
    out
}

/// Resolved source for loading [`VocabConfig`] with explicit vs optional-default semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VocabSource {
    /// Explicit path provided via `--vocab` or `VOICE_VOCAB_FILE` (missing file fails closed).
    Explicit(PathBuf),
    /// Default path under `$HOME/.local/share/voice-agent-poc/vocab.json` (missing is allowed).
    OptionalDefault(PathBuf),
    /// No path configured and `$HOME` is unavailable or empty.
    None,
}

impl VocabSource {
    /// Loads the [`VocabConfig`] described by this source.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if an explicit source cannot be read/parsed or if an
    /// existing optional default file cannot be read/parsed.
    pub fn load(&self) -> Result<VocabConfig, PortError> {
        match self {
            Self::Explicit(path) => VocabConfig::load_from_file(path),
            Self::OptionalDefault(path) => VocabConfig::load_optional_file(path),
            Self::None => Ok(VocabConfig::default()),
        }
    }
}

/// Resolves the active [`VocabSource`] with precedence:
/// `--vocab <PATH>` > non-empty `VOICE_VOCAB_FILE` > optional `$HOME/.local/share/voice-agent-poc/vocab.json`.
#[must_use]
pub fn resolve_vocab_source(
    cli_vocab_path: Option<&Path>,
    env_vocab_file: Option<&OsStr>,
    home: Option<&OsStr>,
) -> VocabSource {
    if let Some(path) = cli_vocab_path
        && !path.as_os_str().is_empty()
    {
        return VocabSource::Explicit(path.to_path_buf());
    }
    if let Some(env_path) = env_vocab_file
        && !env_path.is_empty()
    {
        return VocabSource::Explicit(PathBuf::from(env_path));
    }
    if let Some(home_dir) = home
        && !home_dir.is_empty()
    {
        return VocabSource::OptionalDefault(
            PathBuf::from(home_dir)
                .join(".local")
                .join("share")
                .join("voice-agent-poc")
                .join(DEFAULT_VOCAB_FILENAME),
        );
    }
    VocabSource::None
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LexiconEntry {
    folded_chars: Vec<char>,
    replacement: String,
}

/// Deterministic, single-pass, whole-word, case-insensitive, longest-match-first TTS
/// pronunciation rewriter.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PronunciationLexicon {
    entries: Vec<LexiconEntry>,
}

impl PronunciationLexicon {
    /// Builds a [`PronunciationLexicon`] from a map of spoken terms to phonetic rewrites.
    ///
    /// Empty or whitespace/control-only keys or replacements are ignored. Entries are
    /// matched case-insensitively on whole-word boundaries, longest match first.
    #[must_use]
    pub fn from_map(entries: &BTreeMap<String, String>) -> Self {
        let mut seen = HashSet::with_capacity(entries.len());
        let mut compiled = Vec::with_capacity(entries.len());
        for (raw_key, raw_replacement) in entries {
            let key = sanitize_term(raw_key);
            let replacement = sanitize_term(raw_replacement);
            if key.is_empty() || replacement.is_empty() {
                continue;
            }
            let folded_chars: Vec<char> = key.chars().flat_map(char::to_lowercase).collect();
            if folded_chars.is_empty() || !seen.insert(folded_chars.clone()) {
                continue;
            }
            compiled.push(LexiconEntry {
                folded_chars,
                replacement,
            });
        }
        compiled.sort_by(|left, right| {
            right
                .folded_chars
                .len()
                .cmp(&left.folded_chars.len())
                .then_with(|| left.folded_chars.cmp(&right.folded_chars))
        });
        Self { entries: compiled }
    }

    /// Returns `true` when the lexicon contains no active rewrite rules.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the number of active rewrite rules in the lexicon.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Rewrites `text` in a single non-overlapping left-to-right pass using whole-word,
    /// case-insensitive, longest-match-first matching.
    #[must_use]
    pub fn rewrite(&self, text: &str) -> String {
        if self.entries.is_empty() || text.is_empty() {
            return text.to_owned();
        }

        let orig_chars: Vec<char> = text.chars().collect();
        let mut folded: Vec<(usize, char)> = Vec::with_capacity(orig_chars.len());
        for (orig_idx, &ch) in orig_chars.iter().enumerate() {
            for lower_ch in ch.to_lowercase() {
                folded.push((orig_idx, lower_ch));
            }
        }

        let mut out = String::with_capacity(text.len());
        let mut f_pos: usize = 0;

        while let Some(&(orig_start, _)) = folded.get(f_pos) {
            let at_orig_start = f_pos == 0
                || folded
                    .get(f_pos.saturating_sub(1))
                    .is_some_and(|&(prev_orig, _)| prev_orig != orig_start);
            let left_boundary_ok = at_orig_start
                && (orig_start == 0
                    || orig_chars
                        .get(orig_start.saturating_sub(1))
                        .is_some_and(|&ch| !is_word_char(ch)));

            let mut matched_end: Option<usize> = None;
            if left_boundary_ok {
                for entry in &self.entries {
                    let entry_len = entry.folded_chars.len();
                    let Some(end_f_pos) = f_pos.checked_add(entry_len) else {
                        continue;
                    };
                    let Some(window) = folded.get(f_pos..end_f_pos) else {
                        continue;
                    };
                    let chars_match = window
                        .iter()
                        .zip(&entry.folded_chars)
                        .all(|(&(_, actual), &expected)| actual == expected);
                    if !chars_match {
                        continue;
                    }
                    let Some(&(orig_end, _)) = window.last() else {
                        continue;
                    };
                    let ends_on_orig_boundary = end_f_pos == folded.len()
                        || folded
                            .get(end_f_pos)
                            .is_some_and(|&(next_orig, _)| next_orig != orig_end);
                    let right_boundary_ok = ends_on_orig_boundary
                        && orig_chars
                            .get(orig_end.saturating_add(1))
                            .is_none_or(|&ch| !is_word_char(ch));
                    if right_boundary_ok {
                        out.push_str(&entry.replacement);
                        matched_end = Some(end_f_pos);
                        break;
                    }
                }
            }

            if let Some(next_f_pos) = matched_end {
                f_pos = next_f_pos;
            } else {
                if let Some(&ch) = orig_chars.get(orig_start) {
                    out.push(ch);
                }
                while folded
                    .get(f_pos)
                    .is_some_and(|&(orig_idx, _)| orig_idx == orig_start)
                {
                    f_pos = f_pos.saturating_add(1);
                }
            }
        }

        out
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn json_parsing_supports_defaults_and_rejects_malformed_or_unknown_fields() {
        let empty = VocabConfig::from_json_str("{}").expect("empty object uses defaults");
        assert_eq!(empty, VocabConfig::default(), "empty JSON equals default");

        let partial = VocabConfig::from_json_str(r#"{"vocabulary":["Vortac"]}"#)
            .expect("partial JSON defaults pronunciations");
        assert_eq!(
            partial.vocabulary,
            vec!["Vortac".to_owned()],
            "partial vocabulary parsed"
        );
        assert!(
            partial.pronunciations.is_empty(),
            "omitted pronunciations default to empty"
        );

        let full = VocabConfig::from_json_str(
            r#"{
                "vocabulary": ["Vortac", "Parakeet"],
                "pronunciations": { "Vortac": "Vore-tack", "SQL": "sequel" }
            }"#,
        )
        .expect("full JSON parses cleanly");
        assert_eq!(
            full.normalized_vocabulary(),
            vec!["Vortac".to_owned(), "Parakeet".to_owned()],
            "full vocabulary normalized"
        );
        assert_eq!(
            full.pronunciation_lexicon().rewrite("Vortac uses SQL."),
            "Vore-tack uses sequel.",
            "compiled lexicon rewrites terms"
        );

        let malformed =
            VocabConfig::from_json_str("{not json").expect_err("malformed JSON must fail closed");
        assert!(
            matches!(malformed, PortError::Failed(_)),
            "malformed JSON maps to PortError::Failed: {malformed:?}"
        );

        let unknown = VocabConfig::from_json_str(r#"{"vocabulary":[],"extra":123}"#)
            .expect_err("unknown fields must be rejected");
        assert!(
            matches!(unknown, PortError::Failed(_)),
            "unknown JSON field maps to PortError::Failed: {unknown:?}"
        );
    }

    #[test]
    fn file_loaders_enforce_required_and_optional_error_semantics() {
        let dir = tempdir().expect("create tempdir");
        let missing = dir.path().join("missing.json");

        let missing_req = VocabConfig::load_from_file(&missing)
            .expect_err("load_from_file must fail on missing file");
        assert!(
            matches!(missing_req, PortError::Failed(_)),
            "missing required file maps to PortError::Failed"
        );

        let missing_opt = VocabConfig::load_optional_file(&missing)
            .expect("load_optional_file returns default on NotFound");
        assert_eq!(
            missing_opt,
            VocabConfig::default(),
            "missing optional file returns default"
        );

        // Passing a directory fails closed for both required and optional loaders.
        let dir_req =
            VocabConfig::load_from_file(dir.path()).expect_err("load_from_file fails on directory");
        assert!(
            matches!(dir_req, PortError::Failed(_)),
            "directory required load maps to PortError::Failed"
        );
        let dir_opt = VocabConfig::load_optional_file(dir.path())
            .expect_err("load_optional_file fails on non-NotFound error");
        assert!(
            matches!(dir_opt, PortError::Failed(_)),
            "directory optional load maps to PortError::Failed"
        );

        let bad_json = dir.path().join("bad.json");
        fs::write(&bad_json, "{invalid").expect("write malformed JSON");
        assert!(
            matches!(
                VocabConfig::load_from_file(&bad_json),
                Err(PortError::Failed(_))
            ),
            "load_from_file fails on malformed JSON"
        );
        assert!(
            matches!(
                VocabConfig::load_optional_file(&bad_json),
                Err(PortError::Failed(_))
            ),
            "load_optional_file fails closed on existing malformed JSON"
        );

        let unknown_key = dir.path().join("unknown.json");
        fs::write(&unknown_key, r#"{"unknownKey":true}"#).expect("write unknown key JSON");
        assert!(
            matches!(
                VocabConfig::load_from_file(&unknown_key),
                Err(PortError::Failed(_))
            ),
            "load_from_file fails on unknown key"
        );
        assert!(
            matches!(
                VocabConfig::load_optional_file(&unknown_key),
                Err(PortError::Failed(_))
            ),
            "load_optional_file fails closed on existing unknown key JSON"
        );

        let valid = dir.path().join("valid.json");
        fs::write(&valid, r#"{"vocabulary":["Vortac"]}"#).expect("write valid JSON");
        let loaded = VocabConfig::load_from_file(&valid).expect("load valid JSON");
        assert_eq!(
            loaded.vocabulary,
            vec!["Vortac".to_owned()],
            "valid file loaded"
        );
    }

    #[test]
    fn normalizes_terms_with_control_stripping_trimming_and_case_insensitive_dedup() {
        let cfg = VocabConfig {
            vocabulary: vec![
                "  Vort\0ac\n ".to_owned(),
                "\t \r\n".to_owned(),
                String::new(),
                "vortac".to_owned(),
                "VORTAC".to_owned(),
                "  Kokoro\t ".to_owned(),
                "kokoro".to_owned(),
                "Parakeet".to_owned(),
            ],
            pronunciations: BTreeMap::new(),
        };

        assert_eq!(
            cfg.normalized_vocabulary(),
            vec![
                "Vortac".to_owned(),
                "Kokoro".to_owned(),
                "Parakeet".to_owned(),
            ],
            "normalization trims, strips control chars, drops blanks, and preserves first-seen spelling"
        );
    }

    #[test]
    fn resolve_vocab_source_enforces_precedence_and_load_semantics() {
        let cli = Path::new("/tmp/cli-vocab.json");
        assert_eq!(
            resolve_vocab_source(
                Some(cli),
                Some(OsStr::new("/tmp/env-vocab.json")),
                Some(OsStr::new("/home/alice")),
            ),
            VocabSource::Explicit(cli.to_path_buf()),
            "--vocab overrides VOICE_VOCAB_FILE and HOME"
        );

        assert_eq!(
            resolve_vocab_source(
                None,
                Some(OsStr::new("/tmp/env-vocab.json")),
                Some(OsStr::new("/home/alice")),
            ),
            VocabSource::Explicit(PathBuf::from("/tmp/env-vocab.json")),
            "non-empty VOICE_VOCAB_FILE overrides HOME default"
        );

        assert_eq!(
            resolve_vocab_source(None, Some(OsStr::new("")), Some(OsStr::new("/home/alice"))),
            VocabSource::OptionalDefault(PathBuf::from(
                "/home/alice/.local/share/voice-agent-poc/vocab.json"
            )),
            "empty VOICE_VOCAB_FILE falls through to HOME default"
        );

        assert_eq!(
            resolve_vocab_source(None, None, Some(OsStr::new(""))),
            VocabSource::None,
            "empty HOME resolves to VocabSource::None"
        );
        assert_eq!(
            resolve_vocab_source(None, None, None),
            VocabSource::None,
            "missing HOME resolves to VocabSource::None"
        );

        let dir = tempdir().expect("create tempdir");
        let default_path = dir
            .path()
            .join(".local")
            .join("share")
            .join("voice-agent-poc")
            .join(DEFAULT_VOCAB_FILENAME);
        let opt_source = resolve_vocab_source(None, None, Some(dir.path().as_os_str()));
        assert_eq!(
            opt_source,
            VocabSource::OptionalDefault(default_path.clone()),
            "HOME resolves OptionalDefault path"
        );
        assert_eq!(
            opt_source.load().expect("missing optional default is ok"),
            VocabConfig::default(),
            "missing optional default returns default config"
        );
        assert_eq!(
            VocabSource::None.load().expect("VocabSource::None is ok"),
            VocabConfig::default(),
            "VocabSource::None returns default config"
        );
        let missing_explicit = VocabSource::Explicit(dir.path().join("nope.json"))
            .load()
            .expect_err("missing explicit source must fail closed");
        assert!(
            matches!(missing_explicit, PortError::Failed(_)),
            "missing explicit source returns PortError::Failed"
        );

        fs::create_dir_all(default_path.parent().expect("parent exists")).expect("create data dir");
        fs::write(&default_path, r#"{"vocabulary":["Vortac"]}"#).expect("write default vocab");
        let loaded_default = opt_source.load().expect("existing optional default loads");
        assert_eq!(
            loaded_default.vocabulary,
            vec!["Vortac".to_owned()],
            "existing optional default config loaded"
        );
    }

    #[test]
    fn pronunciation_lexicon_rewrites_whole_words_longest_first_in_single_pass() {
        let mut map = BTreeMap::new();
        drop(map.insert("Vortac".to_owned(), "Vore-tack".to_owned()));
        drop(map.insert("SQL".to_owned(), "sequel".to_owned()));
        drop(map.insert("New York".to_owned(), "Big Apple".to_owned()));
        drop(map.insert("New York City".to_owned(), "Empire State".to_owned()));
        drop(map.insert("C++".to_owned(), "C plus plus".to_owned()));
        drop(map.insert("alpha".to_owned(), "beta".to_owned()));
        drop(map.insert("beta".to_owned(), "gamma".to_owned()));
        drop(map.insert("   ".to_owned(), "ignored".to_owned()));
        drop(map.insert("ignored".to_owned(), "\t\n".to_owned()));

        let lexicon = PronunciationLexicon::from_map(&map);
        assert_eq!(lexicon.len(), 7, "blank keys and replacements are ignored");
        assert!(!lexicon.is_empty(), "populated lexicon is not empty");

        let empty_lexicon = PronunciationLexicon::default();
        assert!(empty_lexicon.is_empty(), "default lexicon is empty");
        assert_eq!(
            empty_lexicon.rewrite("Vortac SQL"),
            "Vortac SQL",
            "empty lexicon leaves text unchanged"
        );
        assert_eq!(lexicon.rewrite(""), "", "empty input returns empty string");

        // Whole-word case-insensitive, punctuation, and possessives while leaving substrings alone.
        assert_eq!(
            lexicon.rewrite("vortac's (SQL), SQL\u{2019}s MySQL SQLite my_SQL SQL_v2!"),
            "Vore-tack's (sequel), sequel\u{2019}s MySQL SQLite my_SQL SQL_v2!",
            "possessives and punctuation match while MySQL/SQLite/underscore identifiers stay untouched"
        );

        // Longest-match-first.
        assert_eq!(
            lexicon.rewrite("Fly from New York City to new york."),
            "Fly from Empire State to Big Apple.",
            "longer phrase New York City beats New York"
        );

        // Punctuation-containing key at non-word boundaries.
        assert_eq!(
            lexicon.rewrite("Use C++ today, (c++), not C++11."),
            "Use C plus plus today, (C plus plus), not C++11.",
            "punctuation key C++ matches at boundaries and not inside C++11"
        );

        // Single-pass non-overlapping: alpha -> beta must NOT subsequently match beta -> gamma.
        assert_eq!(
            lexicon.rewrite("alpha and beta"),
            "beta and gamma",
            "single-pass rewrite does not re-scan emitted replacements"
        );
    }
}
