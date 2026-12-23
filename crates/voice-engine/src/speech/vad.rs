//! Streaming Silero VAD adapter implementing [`voice_core::ports::VadPort`].

use std::fmt;
use std::path::Path;

use voice_core::ports::{PortError, VadFrames, VadInfo, VadPort};

/// Internal streaming VAD seam allowing model-free unit tests without GGUF/GGML assets.
pub(super) trait VadBackend: Send {
    fn info(&self) -> scriber_engine::VadInfo;
    fn feed(
        &mut self,
        samples: &[f32],
    ) -> Result<scriber_engine::VadFrames, scriber_core::ports::PortError>;
    fn flush(&mut self) -> Result<scriber_engine::VadFrames, scriber_core::ports::PortError>;
    fn reset(&mut self);
}

/// Stateful streaming Silero VAD adapter wrapping `scriber_engine::VadRuntime`.
pub struct SileroVad {
    backend: Box<dyn VadBackend>,
}

impl fmt::Debug for SileroVad {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SileroVad")
            .field("info", &self.info())
            .finish_non_exhaustive()
    }
}

impl SileroVad {
    /// Loads a Silero VAD model from `path` and opens one streaming session.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Unavailable`] if the model or session cannot be initialized.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, PortError> {
        let backend = super::native::load_vad_runtime(path.as_ref())?;
        Ok(Self { backend })
    }

    #[cfg(test)]
    pub(super) fn from_backend(backend: Box<dyn VadBackend>) -> Self {
        Self { backend }
    }

    /// Scores any buffered partial frame with zero padding and resets internal state,
    /// returning the resulting [`VadFrames`] or a [`PortError`].
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] if flushing the underlying VAD runtime fails.
    pub fn flush_frames(&mut self) -> Result<VadFrames, PortError> {
        self.backend
            .flush()
            .map(map_vad_frames)
            .map_err(|err| PortError::Failed(err.to_string()))
    }
}

impl VadPort for SileroVad {
    fn info(&self) -> VadInfo {
        let info = self.backend.info();
        VadInfo {
            sample_rate: info.sample_rate,
            frame_samples: info.frame_samples,
        }
    }

    fn feed(&mut self, samples: &[f32]) -> Result<VadFrames, PortError> {
        self.backend
            .feed(samples)
            .map(map_vad_frames)
            .map_err(|err| PortError::Failed(err.to_string()))
    }

    fn flush(&mut self) {
        drop(self.flush_frames());
    }

    fn reset(&mut self) {
        self.backend.reset();
    }
}

fn map_vad_frames(frames: scriber_engine::VadFrames) -> VadFrames {
    VadFrames {
        probs: frames.probs,
        first_frame: frames.first_frame,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use scriber_core::ports::PortError as ScriberPortError;

    use super::*;

    #[derive(Debug, PartialEq)]
    enum Call {
        Feed(usize),
        Flush,
        Reset,
    }

    struct FakeVadBackend {
        info: scriber_engine::VadInfo,
        feed_replies: VecDeque<Result<scriber_engine::VadFrames, ScriberPortError>>,
        flush_replies: VecDeque<Result<scriber_engine::VadFrames, ScriberPortError>>,
        calls: Arc<Mutex<Vec<Call>>>,
    }

    impl FakeVadBackend {
        fn new(calls: Arc<Mutex<Vec<Call>>>) -> Self {
            Self {
                info: scriber_engine::VadInfo {
                    sample_rate: 16_000,
                    frame_samples: 512,
                },
                feed_replies: VecDeque::new(),
                flush_replies: VecDeque::new(),
                calls,
            }
        }
    }

    impl VadBackend for FakeVadBackend {
        fn info(&self) -> scriber_engine::VadInfo {
            self.info
        }

        fn feed(&mut self, samples: &[f32]) -> Result<scriber_engine::VadFrames, ScriberPortError> {
            self.calls
                .lock()
                .expect("calls lock")
                .push(Call::Feed(samples.len()));
            self.feed_replies
                .pop_front()
                .expect("scripted feed reply available")
        }

        fn flush(&mut self) -> Result<scriber_engine::VadFrames, ScriberPortError> {
            self.calls.lock().expect("calls lock").push(Call::Flush);
            self.flush_replies
                .pop_front()
                .expect("scripted flush reply available")
        }

        fn reset(&mut self) {
            self.calls.lock().expect("calls lock").push(Call::Reset);
        }
    }

    #[test]
    fn built_in_silero_model_loads_in_the_runtime() {
        let temp = tempfile::TempDir::new().expect("tempdir succeeds");
        let path = crate::speech::ensure_silero_vad(temp.path()).expect("install succeeds");

        let vad = SileroVad::load(path).expect("the runtime accepts the v6.3 file");

        assert_eq!(
            vad.info(),
            VadInfo {
                sample_rate: 16_000,
                frame_samples: 512,
            }
        );
    }

    #[test]
    fn silero_vad_streams_frames_and_preserves_metadata() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut backend = FakeVadBackend::new(Arc::clone(&calls));
        backend
            .feed_replies
            .push_back(Ok(scriber_engine::VadFrames {
                probs: Vec::new(),
                first_frame: 0,
            }));
        backend
            .feed_replies
            .push_back(Ok(scriber_engine::VadFrames {
                probs: vec![0.12, 0.88],
                first_frame: 0,
            }));
        backend
            .feed_replies
            .push_back(Ok(scriber_engine::VadFrames {
                probs: vec![0.91],
                first_frame: 2,
            }));

        let mut vad = SileroVad::from_backend(Box::new(backend));
        let vad_port: &mut dyn VadPort = &mut vad;

        assert_eq!(
            vad_port.info(),
            VadInfo {
                sample_rate: 16_000,
                frame_samples: 512,
            },
            "VadInfo matches Silero 16 kHz / 512-sample contract"
        );

        let partial = vad_port.feed(&[0.0; 256]).expect("partial batch succeeds");
        assert!(
            partial.probs.is_empty(),
            "partial frame yields no probabilities yet"
        );
        assert_eq!(partial.first_frame, 0, "first_frame starts at 0");

        let batch1 = vad_port.feed(&[0.1; 768]).expect("second batch succeeds");
        assert_eq!(batch1.probs, vec![0.12, 0.88], "two probabilities emitted");
        assert_eq!(batch1.first_frame, 0, "first_frame matches stream start");

        let batch2 = vad_port.feed(&[0.2; 512]).expect("third batch succeeds");
        assert_eq!(batch2.probs, vec![0.91], "third frame probability emitted");
        assert_eq!(batch2.first_frame, 2, "first_frame advances to 2");

        assert_eq!(
            *calls.lock().expect("calls lock"),
            vec![Call::Feed(256), Call::Feed(768), Call::Feed(512)],
            "backend received all feed lengths in order"
        );
    }

    #[test]
    fn silero_vad_propagates_errors_and_handles_flush_and_reset() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut backend = FakeVadBackend::new(Arc::clone(&calls));
        backend.feed_replies.push_back(Err(ScriberPortError(
            "could not feed VAD stream".to_owned(),
        )));
        backend
            .flush_replies
            .push_back(Ok(scriber_engine::VadFrames {
                probs: vec![0.42],
                first_frame: 3,
            }));
        backend
            .flush_replies
            .push_back(Err(ScriberPortError("flush failed".to_owned())));
        backend
            .flush_replies
            .push_back(Ok(scriber_engine::VadFrames {
                probs: Vec::new(),
                first_frame: 0,
            }));

        let mut vad = SileroVad::from_backend(Box::new(backend));

        let feed_err = vad
            .feed(&[0.0; 512])
            .expect_err("backend feed error must propagate");
        assert_eq!(
            feed_err,
            PortError::Failed("could not feed VAD stream".to_owned()),
            "feed error maps to PortError::Failed"
        );

        let flushed = vad.flush_frames().expect("flush_frames succeeds");
        assert_eq!(
            flushed,
            VadFrames {
                probs: vec![0.42],
                first_frame: 3,
            },
            "flush_frames preserves trailing probabilities and first_frame"
        );

        let flush_err = vad
            .flush_frames()
            .expect_err("flush_frames error must propagate");
        assert_eq!(
            flush_err,
            PortError::Failed("flush failed".to_owned()),
            "flush error maps to PortError::Failed"
        );

        let vad_port: &mut dyn VadPort = &mut vad;
        vad_port.flush();
        vad_port.reset();

        assert_eq!(
            *calls.lock().expect("calls lock"),
            vec![
                Call::Feed(512),
                Call::Flush,
                Call::Flush,
                Call::Flush,
                Call::Reset,
            ],
            "all feed, flush, and reset calls reached backend"
        );
    }
}
