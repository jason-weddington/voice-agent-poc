//! Discovery of complete local Qwen3-TTS checkpoint folders.

use std::path::{Path, PathBuf};

/// Files a local Qwen3-TTS checkpoint folder must contain, as regular files.
pub(super) const CHECKPOINT_FILES: [&str; 7] = [
    "config.json",
    "generation_config.json",
    "vocab.json",
    "merges.txt",
    "model.safetensors",
    "speech_tokenizer/config.json",
    "speech_tokenizer/model.safetensors",
];

/// True when `root` holds every [`CHECKPOINT_FILES`] entry as a regular file.
pub(super) fn is_complete_checkpoint(root: &Path) -> bool {
    CHECKPOINT_FILES
        .iter()
        .all(|file| root.join(file).is_file())
}

/// A complete local Qwen3-TTS checkpoint folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TtsCheckpoint {
    /// Folder name.
    pub name: String,
    /// Absolute path of the folder.
    pub path: PathBuf,
}

/// Lists the complete checkpoint folders that sit directly in `dir`, sorted by name.
///
/// A missing or unreadable directory yields an empty list.
#[must_use]
pub fn list_tts_checkpoints(dir: &Path) -> Vec<TtsCheckpoint> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<TtsCheckpoint> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let name = entry.file_name().to_str()?.to_owned();
            (path.is_dir() && is_complete_checkpoint(&path)).then_some(TtsCheckpoint { name, path })
        })
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(root: &Path, files: &[&str]) {
        for file in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
            std::fs::write(path, b"x").expect("file");
        }
    }

    #[test]
    fn lists_only_complete_immediate_folders_sorted() {
        let dir = tempfile::tempdir().expect("tempdir");
        seed(&dir.path().join("b-ok"), &CHECKPOINT_FILES);
        seed(&dir.path().join("a-ok"), &CHECKPOINT_FILES);
        seed(
            &dir.path().join("incomplete"),
            &CHECKPOINT_FILES[..CHECKPOINT_FILES.len() - 1],
        );
        seed(&dir.path().join("outer/inner"), &CHECKPOINT_FILES);
        std::fs::write(dir.path().join("ggml-silero.bin"), b"x").expect("plain file");

        let found = list_tts_checkpoints(dir.path());
        let names: Vec<_> = found.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["a-ok", "b-ok"]);
        assert_eq!(found[0].path, dir.path().join("a-ok"));
    }

    #[test]
    fn required_entry_must_be_a_regular_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("odd");
        seed(&root, &CHECKPOINT_FILES[1..]);
        std::fs::create_dir_all(root.join("config.json")).expect("dir in place of file");
        assert_eq!(list_tts_checkpoints(dir.path()).len(), 0);
    }

    #[test]
    fn missing_directory_is_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(list_tts_checkpoints(&dir.path().join("nope")).len(), 0);
    }
}
