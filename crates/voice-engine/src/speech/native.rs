//! Isolated native `scriber-engine` FFI, runtime-loading, and HTTP download leaf.
//!
//! All asset- and FFI-dependent calls (`VadRuntime::load`, `SpeechRuntime::new`,
//! `SpeechRuntime::warm`, `DataDir`, and `HttpDownloader`) live exclusively here so
//! sibling modules stay model-free and testable offline.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use scriber_core::download::Source;
use scriber_core::ports::Transcriber as _;
use scriber_engine::{
    DataDir, DeviceSelection, HttpDownloader, SpeechRuntime, VadFrames, VadInfo, VadRuntime,
};
use voice_core::Language;
use voice_core::ports::PortError;

use super::models::{
    ArtifactSpec, InstallOutcome, ensure_artifact_cancellable, ensure_artifact_with, recognizer_for,
};
use super::vad::VadBackend;

impl VadBackend for VadRuntime {
    fn info(&self) -> VadInfo {
        Self::info(self)
    }

    fn feed(&mut self, samples: &[f32]) -> Result<VadFrames, scriber_core::ports::PortError> {
        Self::feed(self, samples)
    }

    fn flush(&mut self) -> Result<VadFrames, scriber_core::ports::PortError> {
        Self::flush(self)
    }

    fn reset(&mut self) {
        Self::reset(self);
    }
}

pub(super) fn load_vad_runtime(path: &Path) -> Result<Box<dyn VadBackend>, PortError> {
    let runtime = VadRuntime::load(path).map_err(|err| PortError::Unavailable(err.to_string()))?;
    Ok(Box::new(runtime))
}

pub(super) fn open_speech_runtime(
    path: &Path,
    language: Language,
    device: Option<DeviceSelection>,
) -> SpeechRuntime {
    SpeechRuntime::new(recognizer_for(language), path.to_path_buf(), device)
        .with_language(language.code())
}

pub(super) fn load_warmed_speech_runtime(
    path: &Path,
    language: Language,
    device: Option<DeviceSelection>,
) -> Result<SpeechRuntime, PortError> {
    let runtime = open_speech_runtime(path, language, device);
    runtime
        .warm()
        .map_err(|err| PortError::Unavailable(err.to_string()))?;
    Ok(runtime)
}

pub(super) fn download_artifact_default(
    model_dir: &Path,
    filename: &str,
    source: &Source,
    progress: &dyn Fn(u64),
) -> Result<InstallOutcome, PortError> {
    let target_path = model_dir.join(filename);
    let files = DataDir::new(model_dir.to_path_buf());
    let downloader = HttpDownloader::default();
    ensure_artifact_with(
        &target_path,
        filename,
        source,
        &files,
        &downloader,
        progress,
    )
}

pub(super) fn download_recognizer_default(
    model_dir: &Path,
    spec: &ArtifactSpec,
    cancel: &Arc<AtomicBool>,
    progress: &dyn Fn(u64),
) -> Result<InstallOutcome, PortError> {
    ensure_artifact_cancellable(
        &model_dir.join(&spec.filename),
        &spec.filename,
        &spec.source,
        &DataDir::new(model_dir.to_path_buf()),
        &HttpDownloader::default(),
        cancel,
        progress,
    )
}
