//! Isolated native `scriber-engine` FFI, runtime-loading, and model install leaf.
//!
//! All asset- and FFI-dependent calls (`VadRuntime::load`, `SpeechRuntime::new`,
//! `SpeechRuntime::warm`, `DataDir`, and `HttpDownloader`) live exclusively here so
//! sibling modules stay model-free and testable offline.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use scriber_core::download::Source;
use scriber_core::ports::{Downloader, PortError as ScriberPortError, Transcriber as _, fail};
use scriber_engine::{
    DataDir, DeviceSelection, HttpDownloader, SpeechRuntime, VadFrames, VadInfo, VadRuntime,
};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use voice_core::Language;
use voice_core::ports::PortError;

use super::models::{
    ArtifactSpec, EmbeddedSileroVad, InstallOutcome, ModelDownload, aligner_sources,
    download_aligner_with, ensure_artifact_cancellable, ensure_artifact_with, recognizer_for,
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
    second_language: Option<Language>,
    device: Option<DeviceSelection>,
) -> SpeechRuntime {
    let model = recognizer_for(language, second_language);
    let runtime = SpeechRuntime::new(model, path.to_path_buf(), device);
    match second_language {
        Some(_) => runtime.with_detected_language(),
        None => runtime.with_language(language.code()),
    }
}

/// Fixes `runtime` to `language`, or with `None` lets the model detect it, keeping the loaded model.
pub(super) fn set_speech_language(runtime: &mut SpeechRuntime, language: Option<Language>) {
    // The builder methods take the runtime by value, so an empty one stands in meanwhile.
    let placeholder = SpeechRuntime::new(runtime.active_model(), PathBuf::new(), None);
    let owned = std::mem::replace(runtime, placeholder);
    *runtime = match language {
        Some(language) => owned.with_language(language.code()),
        None => owned.with_detected_language(),
    };
}

pub(super) fn load_warmed_speech_runtime(
    path: &Path,
    language: Language,
    second_language: Option<Language>,
    device: Option<DeviceSelection>,
) -> Result<SpeechRuntime, PortError> {
    let runtime = open_speech_runtime(path, language, second_language, device);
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

pub(super) fn install_silero_vad(
    model_dir: &Path,
    filename: &str,
    source: &Source,
) -> Result<(), PortError> {
    ensure_artifact_with(
        &model_dir.join(filename),
        filename,
        source,
        &DataDir::new(model_dir.to_path_buf()),
        &EmbeddedSileroVad,
        &|_| {},
    )
    .map(|_outcome| ())
}

pub(super) fn download_recognizer_default(
    model_dir: &Path,
    spec: &ArtifactSpec,
    mirror: Option<&str>,
    cancel: &Arc<AtomicBool>,
    progress: &dyn Fn(u64),
) -> Result<InstallOutcome, PortError> {
    let mirror = mirror_download(mirror);
    ensure_artifact_cancellable(
        &model_dir.join(&spec.filename),
        &spec.filename,
        &spec.source,
        &DataDir::new(model_dir.to_path_buf()),
        &ModelDownload {
            pinned: &HttpDownloader::default(),
            mirror: mirror
                .as_ref()
                .map(|(base, downloader)| -> (_, &dyn Downloader) { (*base, downloader) }),
            cancel,
        },
        progress,
    )
}

pub(super) fn download_aligner_default(
    dir: &Path,
    mirror: Option<&str>,
    cancel: &Arc<AtomicBool>,
    progress: &dyn Fn(u64),
) -> Result<InstallOutcome, PortError> {
    let mirror = mirror_download(mirror);
    download_aligner_with(
        dir,
        &aligner_sources(),
        &DataDir::new(dir.to_path_buf()),
        &ModelDownload {
            pinned: &HttpDownloader::default(),
            mirror: mirror
                .as_ref()
                .map(|(base, downloader)| -> (_, &dyn Downloader) { (*base, downloader) }),
            cancel,
        },
        progress,
    )
}

struct MirrorDownloader(ureq::Agent);

impl Downloader for MirrorDownloader {
    fn open(&self, url: &str) -> Result<Box<dyn Read>, ScriberPortError> {
        let response = self.0.get(url).call().map_err(fail)?;
        if !response.status().is_success() {
            return Err(fail(response.status()));
        }
        Ok(Box::new(response.into_body().into_reader()))
    }
}

fn mirror_download(base: Option<&str>) -> Option<(&str, MirrorDownloader)> {
    let base = base.filter(|base| !base.is_empty())?;
    let timeout = Some(Duration::from_secs(2));
    let config = ureq::Agent::config_builder()
        .tls_config(
            TlsConfig::builder()
                .provider(TlsProvider::NativeTls)
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .timeout_resolve(timeout)
        .timeout_connect(timeout)
        .timeout_recv_response(timeout)
        .build();
    Some((base, MirrorDownloader(config.into())))
}
