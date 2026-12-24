//! Pinned speech model artifacts, verification, and atomic install helpers.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use scriber_core::download::{Source, fetch_to};
use scriber_core::ports::{Downloader, Files, PortError as ScriberPortError};
use scriber_core::speech::SpeechModel;
use scriber_engine::{ModelInstallState, verify_artifact};
use voice_core::Language;
use voice_core::ports::PortError;

/// Human-readable display name for the pinned Silero VAD model.
pub const SILERO_VAD_NAME: &str = "Silero VAD v6.3";

/// Pinned GGML filename for Silero VAD v6.3.
pub const SILERO_VAD_FILENAME: &str = "ggml-silero-v6.3.bin";

/// Exact byte length of `ggml-silero-v6.3.bin`.
pub const SILERO_VAD_BYTES: u64 = 885_098;

/// Exact lowercase SHA-256 digest of `ggml-silero-v6.3.bin`.
pub const SILERO_VAD_SHA256: &str =
    "925628a8f02bb6474d12398603dc64010918173734667ca30eddff328c1c0683";

/// Short SPDX license identifier for Silero VAD v6.3.
pub const SILERO_VAD_LICENSE: &str = "MIT";

/// The detector model, built into the program because no public host has v6.3 in this format.
///
/// The version tag in its header says 6.2.0, the newest `transcribe-cpp` 0.6.0 accepts.
/// `scripts/convert-silero-vad.py` explains and reproduces the file.
const SILERO_VAD_MODEL: &[u8] = include_bytes!("../../assets/ggml-silero-v6.3.bin");

/// Serves [`SILERO_VAD_MODEL`] to the verified install in place of a network download.
pub(super) struct EmbeddedSileroVad;

impl Downloader for EmbeddedSileroVad {
    fn open(&self, _url: &str) -> Result<Box<dyn Read>, ScriberPortError> {
        Ok(Box::new(SILERO_VAD_MODEL))
    }
}

/// Default Phase 1 ASR model (`ParakeetTdt06bV3`).
pub const PARAKEET_MODEL: SpeechModel = SpeechModel::ParakeetTdt06bV3;

/// Pinned model artifact metadata combining download verification and licensing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactSpec {
    /// Human-readable model name.
    pub name: String,
    /// Expected filename inside the model directory.
    pub filename: String,
    /// Pinned download [`Source`] (URL, exact byte length, lowercase SHA-256).
    pub source: Source,
    /// Short SPDX license identifier.
    pub license: String,
}

/// Outcome of ensuring a pinned artifact is installed and verified on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallOutcome {
    /// Existing file at the target path already matched the pinned byte length and SHA-256.
    AlreadyVerified,
    /// Artifact was missing or invalid and was freshly downloaded and promoted atomically.
    Downloaded,
}

/// The pinned size and digest of [`SILERO_VAD_MODEL`].
fn silero_vad_source() -> Source {
    Source {
        // Empty because the file is never downloaded: it comes from the program.
        url: String::new(),
        bytes: SILERO_VAD_BYTES,
        sha256: SILERO_VAD_SHA256.to_owned(),
    }
}

/// Returns the pinned [`Source`] for [`PARAKEET_MODEL`].
#[must_use]
pub fn parakeet_source() -> Source {
    PARAKEET_MODEL.source()
}

/// Returns the full pinned [`ArtifactSpec`] for [`PARAKEET_MODEL`].
#[must_use]
pub fn parakeet_spec() -> ArtifactSpec {
    model_spec(PARAKEET_MODEL)
}

fn model_spec(model: SpeechModel) -> ArtifactSpec {
    let spec = model.spec();
    ArtifactSpec {
        name: spec.name.clone(),
        filename: spec.filename.clone(),
        source: spec.source(),
        license: spec.licence,
    }
}

/// Returns the speech model that recognizes `language`, or both languages of a session that also
/// has a `second_language`: Qwen3-ASR 1.7B for Chinese, Japanese, Korean and any two languages, and
/// [`PARAKEET_MODEL`] for one of the others.
#[must_use]
pub const fn recognizer_for(language: Language, second_language: Option<Language>) -> SpeechModel {
    if second_language.is_some() {
        return SpeechModel::Qwen3Asr17b;
    }
    match language {
        Language::Chinese | Language::Japanese | Language::Korean => SpeechModel::Qwen3Asr17b,
        Language::English
        | Language::German
        | Language::French
        | Language::Spanish
        | Language::Italian
        | Language::Portuguese
        | Language::Russian => PARAKEET_MODEL,
    }
}

/// Returns the pinned [`ArtifactSpec`] of the model [`recognizer_for`] picks.
pub(crate) fn recognizer_spec(
    language: Language,
    second_language: Option<Language>,
) -> ArtifactSpec {
    model_spec(recognizer_for(language, second_language))
}

/// Returns how many bytes [`download_recognizer`] has to fetch before `language`, and the
/// `second_language` if there is one, can be recognized, or `None` when the recognizer file in `model_dir` is installed and verified.
///
/// This reads and hashes an existing file, so keep it off a UI thread.
#[must_use]
pub fn recognizer_download_size(
    model_dir: &Path,
    language: Language,
    second_language: Option<Language>,
) -> Option<u64> {
    let spec = recognizer_spec(language, second_language);
    match verify_model_artifact(&model_dir.join(&spec.filename), &spec.source) {
        ModelInstallState::Verified => None,
        ModelInstallState::Missing | ModelInstallState::Invalid | ModelInstallState::Unchecked => {
            Some(spec.source.bytes)
        }
    }
}

/// Downloads and verifies the recognizer for `language`, and the `second_language` if there is
/// one, into `model_dir`, unless it is already there. `progress` receives the bytes received so far.
///
/// If configured, `mirror` is tried first and the pinned URL is used if opening the mirror fails.
///
/// Setting `cancel` from any thread, including from `progress`, stops the download at the next
/// block and removes the partial file.
///
/// # Errors
///
/// Returns [`PortError::Cancelled`] if `cancel` stopped the download, and [`PortError::Failed`] if
/// downloading, verification or atomic promotion fails.
///
/// # Examples
///
/// ```no_run
/// use std::path::Path;
/// use std::sync::Arc;
/// use std::sync::atomic::AtomicBool;
///
/// use voice_core::Language;
/// use voice_engine::{download_recognizer, recognizer_download_size};
///
/// let model_dir = Path::new("/path/to/models");
/// let (first, second) = (Language::English, Some(Language::Japanese));
/// if let Some(total) = recognizer_download_size(model_dir, first, second) {
///     let cancel = Arc::new(AtomicBool::new(false));
///     download_recognizer(model_dir, first, second, None, &cancel, &|received| {
///         println!("{received} of {total} bytes");
///     })?;
/// }
/// # Ok::<(), voice_core::ports::PortError>(())
/// ```
pub fn download_recognizer(
    model_dir: &Path,
    language: Language,
    second_language: Option<Language>,
    mirror: Option<&str>,
    cancel: &Arc<AtomicBool>,
    progress: &dyn Fn(u64),
) -> Result<InstallOutcome, PortError> {
    super::native::download_recognizer_default(
        model_dir,
        &recognizer_spec(language, second_language),
        mirror,
        cancel,
        progress,
    )
}

const ALIGNER_FILES: [(&str, u64, &str); 5] = [
    (
        "config.json",
        5_982,
        "d616c65d46c4b90bdc651b0a0963ea932732241140f337f9bb6b0335a9c8ef09",
    ),
    (
        "model.safetensors",
        1_835_544_544,
        "47831d0e82f96b20e9034dba01a075ee06436654719f6a68289e49f1b65ce0e7",
    ),
    (
        "vocab.json",
        2_776_833,
        "ca10d7e9fb3ed18575dd1e277a2579c16d108e32f27439684afa0e10b1440910",
    ),
    (
        "merges.txt",
        1_671_853,
        "8831e4f1a044471340f7c0a83d7bd71306a5b867e95fd870f74d0c5308a904d5",
    ),
    (
        "tokenizer_config.json",
        12_666,
        "3ab80063f8511deb9566e6ad438d17b7a6277fcffd52d92854112f19d36bd81c",
    ),
];

pub(super) fn aligner_sources() -> [(&'static str, Source); 5] {
    ALIGNER_FILES.map(|(filename, bytes, sha256)| {
        (
            filename,
            Source {
                url: format!("https://huggingface.co/Qwen/Qwen3-ForcedAligner-0.6B/resolve/c7cbfc2048c462b0d63a45797104fc9db3ad62b7/{filename}"),
                bytes,
                sha256: sha256.to_owned(),
            },
        )
    })
}

/// Returns the Qwen3-ForcedAligner-0.6B folder under the shared model directory.
#[must_use]
pub fn aligner_model_dir(model_dir: &Path) -> PathBuf {
    model_dir.join("Qwen3-ForcedAligner-0.6B")
}

/// Returns the number of bytes to download for missing or invalid aligner files.
/// Returns `None` when all files verify. Keep this disk and hash work off the UI thread.
#[must_use]
pub fn aligner_download_size(model_dir: &Path) -> Option<u64> {
    aligner_download_size_with(&aligner_model_dir(model_dir), &aligner_sources())
}

fn aligner_download_size_with(dir: &Path, sources: &[(&str, Source)]) -> Option<u64> {
    let bytes = sources
        .iter()
        .filter(|(name, source)| {
            verify_model_artifact(&dir.join(name), source) != ModelInstallState::Verified
        })
        .map(|(_, source)| source.bytes)
        .sum();
    (bytes != 0).then_some(bytes)
}

/// Downloads the missing or invalid aligner files under [`aligner_model_dir`].
/// `progress` receives the cumulative bytes fetched by this call.
/// Each file tries `mirror` first when configured, then the pinned URL if opening fails.
/// Verified files are reusable after a cancelled or failed download.
///
/// # Errors
/// Returns [`PortError::Cancelled`] when cancellation is observed and
/// [`PortError::Failed`] on download, verification, or installation failure.
pub fn download_aligner(
    model_dir: &Path,
    mirror: Option<&str>,
    cancel: &Arc<AtomicBool>,
    progress: &dyn Fn(u64),
) -> Result<InstallOutcome, PortError> {
    super::native::download_aligner_default(&aligner_model_dir(model_dir), mirror, cancel, progress)
}

pub(super) fn download_aligner_with(
    dir: &Path,
    sources: &[(&str, Source)],
    files: &dyn Files,
    download: &ModelDownload<'_>,
    progress: &dyn Fn(u64),
) -> Result<InstallOutcome, PortError> {
    let mut received = 0_u64;
    let mut outcome = InstallOutcome::AlreadyVerified;
    for (name, source) in sources {
        if download.cancel.load(Ordering::Acquire) {
            return Err(PortError::Cancelled);
        }
        if ensure_artifact_cancellable(&dir.join(name), name, source, files, download, &|bytes| {
            progress(received.saturating_add(bytes));
        })? == InstallOutcome::Downloaded
        {
            received = received.saturating_add(source.bytes);
            outcome = InstallOutcome::Downloaded;
        }
    }
    Ok(outcome)
}

/// [`ensure_artifact_with`] that stops once `cancel` is set.
pub(super) fn ensure_artifact_cancellable(
    target_path: &Path,
    target_key: &str,
    source: &Source,
    files: &dyn Files,
    download: &ModelDownload<'_>,
    progress: &dyn Fn(u64),
) -> Result<InstallOutcome, PortError> {
    let downloader = ArtifactDownload {
        download,
        mirror_url: download.mirror.map(|(base, _)| {
            format!(
                "{}/{}/{target_key}",
                base.trim_end_matches('/'),
                source.sha256
            )
        }),
    };
    ensure_artifact_with(
        target_path,
        target_key,
        source,
        files,
        &downloader,
        progress,
    )
    .map_err(|err| {
        if download.cancel.load(Ordering::Acquire) {
            PortError::Cancelled
        } else {
            err
        }
    })
}

pub(super) struct ModelDownload<'a> {
    pub pinned: &'a dyn Downloader,
    pub mirror: Option<(&'a str, &'a dyn Downloader)>,
    pub cancel: &'a Arc<AtomicBool>,
}

struct ArtifactDownload<'a> {
    download: &'a ModelDownload<'a>,
    mirror_url: Option<String>,
}

impl Downloader for ArtifactDownload<'_> {
    fn open(&self, url: &str) -> Result<Box<dyn Read>, ScriberPortError> {
        let cancel = self.download.cancel;
        let check_cancel = || {
            if cancel.load(Ordering::Acquire) {
                Err(ScriberPortError("the download was cancelled".to_owned()))
            } else {
                Ok(())
            }
        };
        check_cancel()?;
        let mirror_body = self
            .download
            .mirror
            .zip(self.mirror_url.as_deref())
            .and_then(|((_, mirror), mirror_url)| mirror.open(mirror_url).ok());
        check_cancel()?;
        let inner = match mirror_body {
            Some(body) => body,
            None => self.download.pinned.open(url)?,
        };
        Ok(Box::new(CancellableReader {
            inner,
            cancel: Arc::clone(cancel),
        }))
    }
}

struct CancellableReader {
    inner: Box<dyn Read>,
    cancel: Arc<AtomicBool>,
}

impl Read for CancellableReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // Not `ErrorKind::Interrupted`, which the download loop retries.
        if self.cancel.load(Ordering::Acquire) {
            return Err(io::Error::other("the download was cancelled"));
        }
        self.inner.read(buf)
    }
}

/// Verifies a local artifact at `path` against `source` using `scriber_engine::verify_artifact`.
#[must_use]
pub fn verify_model_artifact(path: &Path, source: &Source) -> ModelInstallState {
    verify_artifact(path, source)
}

/// Verifies a local Silero VAD v6.3 file at `path`.
#[must_use]
pub fn verify_silero_vad(path: &Path) -> ModelInstallState {
    verify_model_artifact(path, &silero_vad_source())
}

/// Verifies a local Parakeet TDT 0.6B v3 file at `path`.
#[must_use]
pub fn verify_parakeet(path: &Path) -> ModelInstallState {
    verify_model_artifact(path, &parakeet_source())
}

/// Ensures `target_path` matches `source`, skipping download when already [`ModelInstallState::Verified`]
/// and otherwise streaming via `fetch_to` through caller-supplied `files` and `downloader` ports.
///
/// # Errors
///
/// Returns [`PortError::Failed`] if downloading, checksum/size verification, or atomic promotion fails.
pub fn ensure_artifact_with(
    target_path: &Path,
    target_key: &str,
    source: &Source,
    files: &dyn Files,
    downloader: &dyn Downloader,
    progress: &dyn Fn(u64),
) -> Result<InstallOutcome, PortError> {
    match verify_model_artifact(target_path, source) {
        ModelInstallState::Verified => Ok(InstallOutcome::AlreadyVerified),
        ModelInstallState::Missing | ModelInstallState::Invalid | ModelInstallState::Unchecked => {
            fetch_to(target_key, source, files, downloader, progress).map_err(PortError::Failed)?;
            Ok(InstallOutcome::Downloaded)
        }
    }
}

/// Ensures `spec` is installed and verified under `model_dir` using default `DataDir` and
/// `HttpDownloader` adapters.
///
/// # Errors
///
/// Returns [`PortError::Failed`] if downloading, verification, or atomic promotion fails.
pub fn ensure_artifact(
    model_dir: &Path,
    spec: &ArtifactSpec,
    progress: &dyn Fn(u64),
) -> Result<(PathBuf, InstallOutcome), PortError> {
    let outcome = super::native::download_artifact_default(
        model_dir,
        &spec.filename,
        &spec.source,
        progress,
    )?;
    Ok((model_dir.join(&spec.filename), outcome))
}

/// Writes the built-in Silero VAD v6.3 model to `ggml-silero-v6.3.bin` under `model_dir`, unless
/// the verified file is already there, and returns its path. It never uses the network.
///
/// # Errors
///
/// Returns [`PortError::Failed`] if writing, verification, or atomic promotion fails.
pub fn ensure_silero_vad(model_dir: &Path) -> Result<PathBuf, PortError> {
    super::native::install_silero_vad(model_dir, SILERO_VAD_FILENAME, &silero_vad_source())?;
    Ok(model_dir.join(SILERO_VAD_FILENAME))
}

/// Ensures Parakeet TDT 0.6B v3 is installed and verified under `model_dir`.
///
/// # Errors
///
/// Returns [`PortError::Failed`] if downloading, verification, or atomic promotion fails.
pub fn ensure_parakeet(
    model_dir: &Path,
    progress: &dyn Fn(u64),
) -> Result<(PathBuf, InstallOutcome), PortError> {
    ensure_artifact(model_dir, &parakeet_spec(), progress)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::fs::{self, File};
    use std::io::{Cursor, Read};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime};

    use scriber_core::ports::{PortError as ScriberPortError, fail};
    use sha2::{Digest, Sha256};
    use tempfile::TempDir;

    use super::*;

    struct FakeFiles {
        root: PathBuf,
        seq: AtomicU64,
        partials: RefCell<HashMap<String, Vec<u8>>>,
        reserved_partials: RefCell<Vec<String>>,
        removed_paths: RefCell<Vec<String>>,
        renamed_pairs: RefCell<Vec<(String, String)>>,
    }

    impl FakeFiles {
        fn new(root: PathBuf) -> Self {
            Self {
                root,
                seq: AtomicU64::new(0),
                partials: RefCell::default(),
                reserved_partials: RefCell::new(Vec::new()),
                removed_paths: RefCell::new(Vec::new()),
                renamed_pairs: RefCell::new(Vec::new()),
            }
        }
    }

    impl Files for FakeFiles {
        fn read(&self, path: &str) -> Result<Vec<u8>, ScriberPortError> {
            fs::read(self.root.join(path)).map_err(fail)
        }

        fn write(&self, path: &str, bytes: &[u8]) -> Result<(), ScriberPortError> {
            let file = self.root.join(path);
            if let Some(parent) = file.parent() {
                fs::create_dir_all(parent).map_err(fail)?;
            }
            fs::write(file, bytes).map_err(fail)
        }

        fn list(&self, folder: &str) -> Result<Vec<String>, ScriberPortError> {
            let dir = self.root.join(folder);
            fs::create_dir_all(&dir).map_err(fail)?;
            let entries = fs::read_dir(dir).map_err(fail)?;
            Ok(entries
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect())
        }

        fn remove(&self, path: &str) -> Result<(), ScriberPortError> {
            self.removed_paths.borrow_mut().push(path.to_owned());
            let _removed = self
                .partials
                .borrow_mut()
                .remove(path)
                .expect("reserved partial");
            Ok(())
        }

        fn append(&self, path: &str, bytes: &[u8]) -> Result<(), ScriberPortError> {
            self.partials
                .borrow_mut()
                .get_mut(path)
                .expect("reserved partial")
                .extend_from_slice(bytes);
            Ok(())
        }

        fn rename(&self, from: &str, to: &str) -> Result<(), ScriberPortError> {
            self.renamed_pairs
                .borrow_mut()
                .push((from.to_owned(), to.to_owned()));
            // The real verifier reads the installed file from disk.
            let bytes = self
                .partials
                .borrow_mut()
                .remove(from)
                .expect("reserved partial");
            self.write(to, &bytes)
        }

        fn reserve_partial(&self, target: &str) -> Result<Option<String>, ScriberPortError> {
            let seq = self.seq.fetch_add(1, Ordering::Relaxed);
            let partial = format!("{target}.part.{seq}");
            let previous = self
                .partials
                .borrow_mut()
                .insert(partial.clone(), Vec::new());
            assert!(previous.is_none());
            self.reserved_partials.borrow_mut().push(partial.clone());
            Ok(Some(partial))
        }

        fn sync(&self, path: &str) -> Result<(), ScriberPortError> {
            assert!(self.partials.borrow().contains_key(path));
            Ok(())
        }
    }

    struct FakeDownloader {
        reply: Result<Vec<u8>, String>,
        opened_urls: RefCell<Vec<String>>,
    }

    impl FakeDownloader {
        fn with_bytes(bytes: Vec<u8>) -> Self {
            Self {
                reply: Ok(bytes),
                opened_urls: RefCell::new(Vec::new()),
            }
        }

        fn failing(message: &str) -> Self {
            Self {
                reply: Err(message.to_owned()),
                opened_urls: RefCell::new(Vec::new()),
            }
        }
    }

    impl Downloader for FakeDownloader {
        fn open(&self, url: &str) -> Result<Box<dyn Read>, ScriberPortError> {
            self.opened_urls.borrow_mut().push(url.to_owned());
            match &self.reply {
                Ok(bytes) => Ok(Box::new(Cursor::new(bytes.clone()))),
                Err(message) => Err(ScriberPortError(message.clone())),
            }
        }
    }

    fn source_for(payload: &[u8]) -> Source {
        let mut hasher = Sha256::new();
        hasher.update(payload);
        let sha256 = format!("{:x}", hasher.finalize());
        Source {
            url: "https://example.invalid/model.bin".to_owned(),
            bytes: u64::try_from(payload.len()).expect("payload length fits u64"),
            sha256,
        }
    }

    #[test]
    fn pinned_silero_and_parakeet_metadata_match_spec() {
        assert_eq!(SILERO_VAD_NAME, "Silero VAD v6.3", "Silero name");
        assert_eq!(
            SILERO_VAD_FILENAME, "ggml-silero-v6.3.bin",
            "Silero filename"
        );
        let silero = silero_vad_source();
        assert_eq!(silero.url, "", "Silero is never downloaded");
        assert_eq!(silero.bytes, 885_098, "Silero exact byte length");
        assert_eq!(
            silero.sha256, "925628a8f02bb6474d12398603dc64010918173734667ca30eddff328c1c0683",
            "Silero exact SHA-256"
        );
        assert_eq!(SILERO_VAD_LICENSE, "MIT", "Silero MIT license");

        let parakeet = parakeet_spec();
        assert_eq!(
            parakeet.filename,
            PARAKEET_MODEL.filename(),
            "Parakeet filename matches catalog"
        );
        assert_eq!(
            parakeet.source,
            parakeet_source(),
            "Parakeet source matches catalog"
        );
        assert_eq!(parakeet.license, "CC-BY-4.0", "Parakeet CC-BY-4.0 license");
    }

    #[test]
    fn embedded_silero_vad_has_the_pinned_size_and_digest() {
        assert_eq!(SILERO_VAD_MODEL.len(), 885_098);
        assert_eq!(SILERO_VAD_BYTES, 885_098);
        assert_eq!(
            SILERO_VAD_SHA256,
            "925628a8f02bb6474d12398603dc64010918173734667ca30eddff328c1c0683"
        );
        assert_eq!(
            format!("{:x}", Sha256::digest(SILERO_VAD_MODEL)),
            SILERO_VAD_SHA256
        );
    }

    #[test]
    fn ensure_silero_vad_creates_the_folder_and_writes_only_the_model() {
        let temp = TempDir::new().expect("tempdir succeeds");
        let model_dir = temp.path().join("not").join("yet");

        let path = ensure_silero_vad(&model_dir).expect("install succeeds");

        assert_eq!(path, model_dir.join("ggml-silero-v6.3.bin"));
        assert_eq!(fs::read(&path).expect("read model"), SILERO_VAD_MODEL);
        assert_eq!(fs::read_dir(&model_dir).expect("list folder").count(), 1);
    }

    #[test]
    fn ensure_silero_vad_replaces_wrong_bytes() {
        let temp = TempDir::new().expect("tempdir succeeds");
        let target = temp.path().join("ggml-silero-v6.3.bin");
        fs::write(&target, b"wrong").expect("write wrong file");

        let _path = ensure_silero_vad(temp.path()).expect("repair succeeds");

        assert_eq!(fs::read(&target).expect("read model"), SILERO_VAD_MODEL);
    }

    #[test]
    fn ensure_silero_vad_leaves_a_verified_file_alone() {
        let temp = TempDir::new().expect("tempdir succeeds");
        let path = ensure_silero_vad(temp.path()).expect("install succeeds");
        // An old time, so that a rewrite shows however coarse the file system's clock is.
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(old))
            .expect("set modification time");

        let _path = ensure_silero_vad(temp.path()).expect("second call succeeds");

        let modified = fs::metadata(&path).and_then(|meta| meta.modified());
        assert_eq!(modified.expect("modification time"), old);
    }

    #[test]
    fn verify_helpers_distinguish_missing_invalid_and_verified() {
        let temp = TempDir::new().expect("tempdir succeeds");
        let payload = b"silero-test-weights";
        let source = source_for(payload);
        let path = temp.path().join("model.bin");

        assert_eq!(
            verify_model_artifact(&path, &source),
            ModelInstallState::Missing,
            "absent file is Missing"
        );
        assert_eq!(
            verify_silero_vad(&temp.path().join(SILERO_VAD_FILENAME)),
            ModelInstallState::Missing,
            "absent Silero VAD file is Missing"
        );
        assert_eq!(
            verify_parakeet(&temp.path().join(PARAKEET_MODEL.filename())),
            ModelInstallState::Missing,
            "absent Parakeet file is Missing"
        );

        fs::write(&path, b"wrong").expect("write short invalid file");
        assert_eq!(
            verify_model_artifact(&path, &source),
            ModelInstallState::Invalid,
            "wrong size is Invalid"
        );

        let mut wrong_digest = payload.to_vec();
        wrong_digest[0] ^= 0xff;
        fs::write(&path, wrong_digest).expect("write corrupt equal-size file");
        assert_eq!(
            verify_model_artifact(&path, &source),
            ModelInstallState::Invalid,
            "checksum mismatch is Invalid"
        );

        fs::write(&path, payload).expect("write valid file");
        assert_eq!(
            verify_model_artifact(&path, &source),
            ModelInstallState::Verified,
            "matching size and digest is Verified"
        );
    }

    #[test]
    fn ensure_artifact_with_skips_when_already_verified() {
        let temp = TempDir::new().expect("tempdir succeeds");
        let payload = b"verified-model-bytes";
        let source = source_for(payload);
        let target_key = "model.bin";
        let target_path = temp.path().join(target_key);
        fs::write(&target_path, payload).expect("seed verified file");

        let files = FakeFiles::new(temp.path().to_path_buf());
        let downloader = FakeDownloader::with_bytes(b"should-not-be-fetched".to_vec());
        let progress_calls = RefCell::new(Vec::new());

        let outcome = ensure_artifact_with(
            &target_path,
            target_key,
            &source,
            &files,
            &downloader,
            &|bytes| progress_calls.borrow_mut().push(bytes),
        )
        .expect("verified artifact skips cleanly");

        assert_eq!(
            outcome,
            InstallOutcome::AlreadyVerified,
            "verified target skips download"
        );
        assert!(
            downloader.opened_urls.borrow().is_empty(),
            "downloader must not be called when already verified"
        );
        assert!(
            files.reserved_partials.borrow().is_empty(),
            "no partial reserved when already verified"
        );
        assert!(
            files.renamed_pairs.borrow().is_empty(),
            "no rename performed when already verified"
        );
        assert!(
            progress_calls.borrow().is_empty(),
            "progress callback unused when already verified"
        );
    }

    #[test]
    fn ensure_artifact_with_downloads_and_promotes_when_missing_or_invalid() {
        let temp = TempDir::new().expect("tempdir succeeds");
        let payload = vec![0x42; 256];
        let source = source_for(&payload);
        let target_key = "model.bin";
        let target_path = temp.path().join(target_key);

        let files = FakeFiles::new(temp.path().to_path_buf());
        let downloader = FakeDownloader::with_bytes(payload.clone());
        let progress_calls = RefCell::new(Vec::new());

        let outcome = ensure_artifact_with(
            &target_path,
            target_key,
            &source,
            &files,
            &downloader,
            &|bytes| progress_calls.borrow_mut().push(bytes),
        )
        .expect("fresh download succeeds");

        assert_eq!(
            outcome,
            InstallOutcome::Downloaded,
            "missing target is downloaded"
        );
        assert_eq!(
            downloader.opened_urls.borrow().as_slice(),
            [source.url.as_str()],
            "downloader opened pinned URL"
        );
        assert_eq!(
            files.renamed_pairs.borrow().as_slice(),
            [("model.bin.part.0".to_owned(), "model.bin".to_owned(),)],
            "partial atomically renamed to target"
        );
        assert!(
            !progress_calls.borrow().is_empty(),
            "progress callback reports received bytes"
        );
        assert_eq!(
            verify_model_artifact(&target_path, &source),
            ModelInstallState::Verified,
            "promoted artifact verifies cleanly"
        );

        // Overwrite with corrupt bytes -> Invalid triggers re-download & atomic replacement.
        fs::write(&target_path, b"corrupted").expect("write invalid artifact");
        let outcome_reinstall = ensure_artifact_with(
            &target_path,
            target_key,
            &source,
            &files,
            &downloader,
            &|_| {},
        )
        .expect("invalid artifact re-downloads cleanly");
        assert_eq!(
            outcome_reinstall,
            InstallOutcome::Downloaded,
            "invalid existing file triggers fresh download"
        );
        assert_eq!(
            fs::read(&target_path).expect("read replaced artifact"),
            payload,
            "invalid artifact replaced with verified bytes"
        );
    }

    #[test]
    fn ensure_artifact_with_rejects_checksum_and_size_mismatches_and_cleans_partial() {
        let temp = TempDir::new().expect("tempdir succeeds");
        let expected_payload = b"expected-authentic-payload";
        let source = source_for(expected_payload);
        let target_key = "model.bin";
        let target_path = temp.path().join(target_key);

        // 1. Exact size, wrong checksum.
        let mut wrong_bytes = expected_payload.to_vec();
        wrong_bytes[0] ^= 0xff;
        let files = FakeFiles::new(temp.path().to_path_buf());
        let downloader = FakeDownloader::with_bytes(wrong_bytes);
        let checksum_err = ensure_artifact_with(
            &target_path,
            target_key,
            &source,
            &files,
            &downloader,
            &|_| {},
        )
        .expect_err("checksum mismatch must fail");
        assert!(
            matches!(checksum_err, PortError::Failed(ref msg) if msg.contains("checksum")),
            "checksum mismatch error mentions checksum: {checksum_err:?}"
        );
        assert!(
            !target_path.exists(),
            "target file must not exist after checksum failure"
        );
        assert_eq!(
            files.removed_paths.borrow().as_slice(),
            ["model.bin.part.0"],
            "reserved partial cleaned up after checksum failure"
        );

        // 2. Truncated short payload.
        let files_short = FakeFiles::new(temp.path().to_path_buf());
        let downloader_short = FakeDownloader::with_bytes(b"short".to_vec());
        let short_err = ensure_artifact_with(
            &target_path,
            target_key,
            &source,
            &files_short,
            &downloader_short,
            &|_| {},
        )
        .expect_err("short payload must fail");
        assert!(
            matches!(short_err, PortError::Failed(ref msg) if msg.contains("stopped after")),
            "short size mismatch reports truncated byte count: {short_err:?}"
        );
        assert!(
            !target_path.exists(),
            "target absent after short size failure"
        );

        // 3. Oversized payload.
        let mut oversized = expected_payload.to_vec();
        oversized.push(0x99);
        let files_long = FakeFiles::new(temp.path().to_path_buf());
        let downloader_long = FakeDownloader::with_bytes(oversized);
        let long_err = ensure_artifact_with(
            &target_path,
            target_key,
            &source,
            &files_long,
            &downloader_long,
            &|_| {},
        )
        .expect_err("oversized payload must fail");
        assert!(
            matches!(long_err, PortError::Failed(ref msg) if msg.contains("larger than expected")),
            "oversized mismatch reports size overflow: {long_err:?}"
        );
        assert!(
            !target_path.exists(),
            "target absent after oversized failure"
        );

        // 4. Downloader open error.
        let files_net = FakeFiles::new(temp.path().to_path_buf());
        let downloader_net = FakeDownloader::failing("connection refused");
        let net_err = ensure_artifact_with(
            &target_path,
            target_key,
            &source,
            &files_net,
            &downloader_net,
            &|_| {},
        )
        .expect_err("downloader error must fail");
        assert_eq!(
            net_err,
            PortError::Failed("connection refused".to_owned()),
            "downloader error propagates as PortError::Failed"
        );
        assert_eq!(
            files_net.removed_paths.borrow().as_slice(),
            ["model.bin.part.0"],
            "reserved partial cleaned up after downloader error"
        );
    }

    #[test]
    fn recognizer_for_picks_qwen_for_cjk_and_parakeet_otherwise() {
        for language in Language::ALL {
            let expected = match language {
                Language::Chinese | Language::Japanese | Language::Korean => {
                    SpeechModel::Qwen3Asr17b
                }
                Language::English
                | Language::German
                | Language::French
                | Language::Spanish
                | Language::Italian
                | Language::Portuguese
                | Language::Russian => SpeechModel::ParakeetTdt06bV3,
            };
            assert_eq!(recognizer_for(language, None), expected, "{language}");
            let transcriber =
                crate::speech::SpeechTranscriber::open("/nonexistent/model", language, None, None);
            assert_eq!(transcriber.active_model(), expected, "{language}");
        }
    }

    #[test]
    fn download_size_is_the_pinned_size_until_the_file_verifies() {
        let temp = TempDir::new().expect("tempdir succeeds");
        for language in [Language::Japanese, Language::English] {
            let model = recognizer_for(language, None);
            let expected = Some(model.source().bytes);
            assert_eq!(
                recognizer_download_size(temp.path(), language, None),
                expected,
                "{language}: empty folder"
            );
            fs::write(temp.path().join(model.filename()), b"wrong").expect("write wrong file");
            assert_eq!(
                recognizer_download_size(temp.path(), language, None),
                expected,
                "{language}: wrong content"
            );
        }
    }

    #[test]
    fn any_two_languages_need_qwen_and_its_download() {
        let temp = TempDir::new().expect("tempdir succeeds");
        let qwen = SpeechModel::Qwen3Asr17b;
        for first in Language::ALL {
            for second in Language::ALL.into_iter().filter(|second| *second != first) {
                let pair = format!("{first} and {second}");
                assert_eq!(recognizer_for(first, Some(second)), qwen, "{pair}");
                assert_eq!(
                    recognizer_download_size(temp.path(), first, Some(second)),
                    Some(qwen.source().bytes),
                    "{pair}"
                );
            }
        }
    }

    #[test]
    fn mirror_falls_back_only_when_opening_fails() {
        let payload = b"model";
        let source = source_for(payload);
        let base = "https://example.test/models/";
        for (mirror, falls_back, succeeds) in [
            (FakeDownloader::with_bytes(payload.to_vec()), false, true),
            (FakeDownloader::failing("HTTP 404"), true, true),
            (FakeDownloader::failing("connection refused"), true, true),
            (FakeDownloader::with_bytes(b"wrong".to_vec()), false, false),
            (
                FakeDownloader::with_bytes(b"shorter".to_vec()),
                false,
                false,
            ),
        ] {
            let temp = TempDir::new().expect("tempdir");
            let target = temp.path().join("model.bin");
            let files = FakeFiles::new(temp.path().to_path_buf());
            let pinned = FakeDownloader::with_bytes(payload.to_vec());
            let cancel = Arc::new(AtomicBool::new(false));
            let download = ModelDownload {
                pinned: &pinned,
                mirror: Some((base, &mirror)),
                cancel: &cancel,
            };
            let progress = RefCell::new(Vec::new());
            let result = ensure_artifact_cancellable(
                &target,
                "model.bin",
                &source,
                &files,
                &download,
                &|bytes| progress.borrow_mut().push(bytes),
            );
            assert_eq!(
                *mirror.opened_urls.borrow(),
                [format!(
                    "https://example.test/models/{}/model.bin",
                    source.sha256
                )]
            );
            if falls_back {
                assert_eq!(
                    pinned.opened_urls.borrow().as_slice(),
                    [source.url.as_str()]
                );
            } else {
                assert!(pinned.opened_urls.borrow().is_empty());
            }
            if succeeds {
                assert_eq!(result, Ok(InstallOutcome::Downloaded));
                assert_eq!(fs::read(target).expect("installed model"), payload);
                assert_eq!(progress.borrow().last(), Some(&source.bytes));
            } else {
                assert!(matches!(result, Err(PortError::Failed(_))));
                assert!(!target.exists());
            }
            assert!(files.partials.borrow().is_empty());
        }
    }

    #[test]
    fn cancelling_from_progress_leaves_no_target_or_partial() {
        let temp = TempDir::new().expect("tempdir succeeds");
        let payload = vec![0x5a; 4 * 65_536];
        let source = source_for(&payload);
        let files = FakeFiles::new(temp.path().to_path_buf());
        let downloader = FakeDownloader::with_bytes(payload);
        let pinned = FakeDownloader::failing("must not fall back");
        let cancel = Arc::new(AtomicBool::new(false));
        let calls = RefCell::new(0_usize);

        let result = ensure_artifact_cancellable(
            &temp.path().join("model.bin"),
            "model.bin",
            &source,
            &files,
            &ModelDownload {
                pinned: &pinned,
                mirror: Some(("https://example.test", &downloader)),
                cancel: &cancel,
            },
            &|_| {
                *calls.borrow_mut() += 1;
                cancel.store(true, Ordering::Release);
            },
        );

        assert!(pinned.opened_urls.borrow().is_empty());
        assert!(files.partials.borrow().is_empty());
        assert_eq!(result, Err(PortError::Cancelled));
        assert_eq!(*calls.borrow(), 1, "no block is read after cancelling");
        assert_eq!(
            fs::read_dir(temp.path()).expect("list folder").count(),
            0,
            "neither target nor partial is left"
        );
    }

    #[test]
    fn uncancelled_download_reports_progress_installs_and_then_skips() {
        let temp = TempDir::new().expect("tempdir succeeds");
        let payload = vec![0x5a; 4 * 65_536];
        let source = source_for(&payload);
        let target = temp.path().join("model.bin");
        let files = FakeFiles::new(temp.path().to_path_buf());
        let downloader = FakeDownloader::with_bytes(payload);
        let cancel = Arc::new(AtomicBool::new(false));
        let received = RefCell::new(Vec::new());
        let ensure = || {
            ensure_artifact_cancellable(
                &target,
                "model.bin",
                &source,
                &files,
                &ModelDownload {
                    pinned: &downloader,
                    mirror: None,
                    cancel: &cancel,
                },
                &|bytes| received.borrow_mut().push(bytes),
            )
        };

        assert_eq!(ensure(), Ok(InstallOutcome::Downloaded));
        assert_eq!(
            verify_model_artifact(&target, &source),
            ModelInstallState::Verified
        );
        assert!(received.borrow().len() > 1, "more than one progress report");
        assert!(received.borrow().is_sorted_by(|a, b| a < b), "increasing");

        assert_eq!(ensure(), Ok(InstallOutcome::AlreadyVerified));
        assert_eq!(downloader.opened_urls.borrow().len(), 1, "not reopened");
    }
    #[test]
    fn aligner_manifest_lists_every_file_the_loader_reads() {
        // qwen3_tts_mlx::Aligner::load reads these files.
        assert_eq!(
            ALIGNER_FILES.map(|(name, _, _)| name),
            [
                "config.json",
                "model.safetensors",
                "vocab.json",
                "merges.txt",
                "tokenizer_config.json",
            ],
        );
    }

    #[test]
    fn aligner_downloads_only_the_missing_tokenizer_config() {
        let temp = TempDir::new().expect("tempdir succeeds");
        let dir = aligner_model_dir(temp.path());
        let files = FakeFiles::new(dir.clone());
        let payload = vec![0x5a; 12_666];
        let sources = aligner_sources().map(|(name, mut source)| {
            let contents = if name == "tokenizer_config.json" {
                payload.as_slice()
            } else {
                files.write(name, b"installed").expect("seed verified file");
                b"installed"
            };
            let fixture = source_for(contents);
            source.bytes = fixture.bytes;
            source.sha256 = fixture.sha256;
            (name, source)
        });
        let downloader = FakeDownloader::with_bytes(payload);
        let cancel = Arc::new(AtomicBool::new(false));
        assert_eq!(aligner_download_size_with(&dir, &sources), Some(12_666));
        assert_eq!(
            download_aligner_with(
                &dir,
                &sources,
                &files,
                &ModelDownload {
                    pinned: &downloader,
                    mirror: None,
                    cancel: &cancel,
                },
                &|_| {},
            ),
            Ok(InstallOutcome::Downloaded),
        );
        assert_eq!(
            downloader.opened_urls.borrow().as_slice(),
            [sources[4].1.url.as_str()],
        );
        assert_eq!(aligner_download_size_with(&dir, &sources), None);
    }

    #[test]
    fn aligner_skips_verified_files_and_repairs_corrupt_files_with_cumulative_progress() {
        let temp = TempDir::new().expect("tempdir succeeds");
        let dir = aligner_model_dir(temp.path());
        assert_eq!(dir, temp.path().join("Qwen3-ForcedAligner-0.6B"));
        assert_eq!(aligner_download_size(temp.path()), Some(1_840_011_878));

        let payload = b"test";
        let sources = ALIGNER_FILES.map(|(name, _, _)| (name, source_for(payload)));
        let files = FakeFiles::new(dir.clone());
        let downloader = FakeDownloader::with_bytes(payload.to_vec());
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = RefCell::new(Vec::new());
        let download = || {
            download_aligner_with(
                &dir,
                &sources,
                &files,
                &ModelDownload {
                    pinned: &downloader,
                    mirror: None,
                    cancel: &cancel,
                },
                &|bytes| {
                    progress.borrow_mut().push(bytes);
                },
            )
        };

        assert_eq!(aligner_download_size_with(&dir, &sources), Some(20));
        files
            .write("config.json", payload)
            .expect("seed valid config");
        assert_eq!(aligner_download_size_with(&dir, &sources), Some(16));
        files
            .write("vocab.json", b"oops")
            .expect("seed same-size corrupt vocab");
        assert_eq!(aligner_download_size_with(&dir, &sources), Some(16));
        assert_eq!(download(), Ok(InstallOutcome::Downloaded));
        assert_eq!(aligner_download_size_with(&dir, &sources), None);
        assert_eq!(download(), Ok(InstallOutcome::AlreadyVerified));
        assert_eq!(*progress.borrow(), [4, 8, 12, 16]);
        assert_eq!(downloader.opened_urls.borrow().len(), 4);
    }

    #[test]
    fn aligner_failed_downloads_clean_up_and_keep_verified_files() {
        let temp = TempDir::new().expect("tempdir succeeds");
        let dir = aligner_model_dir(temp.path());
        let payload = vec![0x5a; 4 * 65_536];
        let sources = ALIGNER_FILES.map(|(name, _, _)| (name, source_for(&payload)));
        let files = FakeFiles::new(dir.clone());
        files
            .write("config.json", &payload)
            .expect("seed valid config");
        let cancel = Arc::new(AtomicBool::new(false));
        let downloader = FakeDownloader::with_bytes(payload.clone());
        let result = download_aligner_with(
            &dir,
            &sources,
            &files,
            &ModelDownload {
                pinned: &downloader,
                mirror: None,
                cancel: &cancel,
            },
            &|_| {
                cancel.store(true, Ordering::Release);
            },
        );
        assert_eq!(result, Err(PortError::Cancelled));
        assert!(files.partials.borrow().is_empty());
        assert_eq!(downloader.opened_urls.borrow().len(), 1);

        cancel.store(false, Ordering::Release);
        for failing_downloader in [
            FakeDownloader::with_bytes(vec![0x11; payload.len()]),
            FakeDownloader::failing("connection refused"),
        ] {
            let failure = download_aligner_with(
                &dir,
                &sources,
                &files,
                &ModelDownload {
                    pinned: &failing_downloader,
                    mirror: None,
                    cancel: &cancel,
                },
                &|_| {},
            );
            assert!(matches!(failure, Err(PortError::Failed(_))));
            assert!(files.partials.borrow().is_empty());
        }
        assert_eq!(fs::read_dir(&dir).expect("list installed files").count(), 1);
        assert_eq!(
            fs::read(dir.join("config.json")).expect("read verified config"),
            payload
        );
    }
}
