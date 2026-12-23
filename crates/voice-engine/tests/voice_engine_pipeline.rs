//! Multi-threaded end-to-end integration tests for [`VoiceEngine`].

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::fs;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use tempfile::tempdir;
    use voice_core::ports::{
        AudioChunk, CancelCheck, Clock, LlmClient, PortError, TranscriberPort, TtsEngine,
        VadFrames, VadInfo, VadPort,
    };
    use voice_core::{
        ChatMessage, ChatRole, ClauseSplitterConfig, ResponderEvent, SessionConfig, SessionState,
        TurnId,
    };
    use voice_engine::audio::{
        CaptureWriter, DuplexAudioConfig, DuplexPipeline, DuplexPipelineParts, DuplexStreamFormat,
        PlaybackRenderer, PlaybackShared,
    };
    use voice_engine::{
        AudioCaptureHalf, AudioPlaybackHalf, ChannelTelemetryObserver, EnginePorts, HeardPhrase,
        LoggedSessionState, MonotonicClock, PronunciationLexicon, RecordingCaptureHalf,
        SESSION_LOG_SCHEMA_VERSION, SessionLog, SessionLogObserver, SessionLogRecord,
        SessionMetadata, TelemetryObserver, TransitionRecord, TurnReport, TurnReportOutcome,
        VecTelemetryObserver, VoiceEngine, VoiceEngineConfig, decode_wav_to_16khz_mono,
        encode_pcm16_wav, run_replay_file_with_ports, run_replay_with_ports,
    };

    fn test_session_config() -> SessionConfig {
        SessionConfig {
            pre_roll_frames: 2,
            onset_voiced_frames: 2,
            silence_hysteresis_frames: 2,
            barge_in_duck_frames: 2,
            barge_in_voiced_frames: 2,
            vad_speech_threshold: 0.5,
            barge_in_speech_threshold: 0.7,
            clause: ClauseSplitterConfig {
                min_first_clause_chars: 10,
                ..ClauseSplitterConfig::default()
            },
            ..SessionConfig::default()
        }
    }

    fn test_engine_config(max_turns: Option<usize>) -> VoiceEngineConfig {
        VoiceEngineConfig {
            session: test_session_config(),
            tts_queue_capacity: 4,
            playback_queue_capacity: 8,
            playback_slice_ms: 20,
            playback_write_timeout: Duration::from_millis(250),
            poll_interval: Duration::from_millis(1),
            max_turns,
            pronunciation_lexicon: PronunciationLexicon::default(),
        }
    }

    struct AmplitudeVad {
        frame_samples: usize,
        next_frame: u64,
    }

    impl AmplitudeVad {
        const fn new(frame_samples: usize) -> Self {
            Self {
                frame_samples,
                next_frame: 0,
            }
        }
    }

    impl VadPort for AmplitudeVad {
        fn info(&self) -> VadInfo {
            VadInfo {
                sample_rate: 16_000,
                frame_samples: self.frame_samples,
            }
        }

        fn feed(&mut self, samples: &[f32]) -> Result<VadFrames, PortError> {
            let peak = samples
                .iter()
                .copied()
                .map(f32::abs)
                .fold(0.0_f32, f32::max);
            let prob = if peak >= 0.35 {
                0.95
            } else if peak >= 0.15 {
                0.60
            } else {
                0.05
            };
            let first_frame = self.next_frame;
            self.next_frame = self.next_frame.saturating_add(1);
            Ok(VadFrames {
                probs: vec![prob],
                first_frame,
            })
        }

        fn flush(&mut self) {}

        fn reset(&mut self) {
            self.next_frame = 0;
        }
    }

    struct FnTranscriber<F> {
        handler: F,
    }

    impl<F> FnTranscriber<F>
    where
        F: FnMut(TurnId, &[f32], u32) -> Result<String, PortError> + Send,
    {
        const fn new(handler: F) -> Self {
            Self { handler }
        }
    }

    impl<F> TranscriberPort for FnTranscriber<F>
    where
        F: FnMut(TurnId, &[f32], u32) -> Result<String, PortError> + Send,
    {
        fn transcribe(
            &mut self,
            turn_id: TurnId,
            pcm: &[f32],
            sample_rate_hz: u32,
        ) -> Result<String, PortError> {
            (self.handler)(turn_id, pcm, sample_rate_hz)
        }
    }

    struct FnLlm<F> {
        handler: F,
    }

    impl<F> FnLlm<F>
    where
        F: FnMut(
                TurnId,
                &[ChatMessage],
                &dyn CancelCheck,
                &mut dyn FnMut(ResponderEvent),
            ) -> Result<(), PortError>
            + Send,
    {
        const fn new(handler: F) -> Self {
            Self { handler }
        }
    }

    impl<F> LlmClient for FnLlm<F>
    where
        F: FnMut(
                TurnId,
                &[ChatMessage],
                &dyn CancelCheck,
                &mut dyn FnMut(ResponderEvent),
            ) -> Result<(), PortError>
            + Send,
    {
        fn stream_response(
            &mut self,
            turn_id: TurnId,
            messages: &[ChatMessage],
            cancel: &dyn CancelCheck,
            on_event: &mut dyn FnMut(ResponderEvent),
        ) -> Result<(), PortError> {
            (self.handler)(turn_id, messages, cancel, on_event)
        }
    }

    struct FnTts<F> {
        handler: F,
    }

    impl<F> FnTts<F>
    where
        F: FnMut(
                TurnId,
                &str,
                &dyn CancelCheck,
                &mut dyn FnMut(AudioChunk),
            ) -> Result<(), PortError>
            + Send,
    {
        const fn new(handler: F) -> Self {
            Self { handler }
        }
    }

    impl<F> TtsEngine for FnTts<F>
    where
        F: FnMut(
                TurnId,
                &str,
                &dyn CancelCheck,
                &mut dyn FnMut(AudioChunk),
            ) -> Result<(), PortError>
            + Send,
    {
        fn synthesize_clause(
            &mut self,
            turn_id: TurnId,
            clause_text: &str,
            cancel: &dyn CancelCheck,
            on_chunk: &mut dyn FnMut(AudioChunk),
        ) -> Result<(), PortError> {
            (self.handler)(turn_id, clause_text, cancel, on_chunk)
        }
    }

    struct SimAudioDriver {
        stop: Arc<AtomicBool>,
        tx: mpsc::Sender<Vec<f32>>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl SimAudioDriver {
        fn spawn(capture_writer: CaptureWriter, playback_renderer: PlaybackRenderer) -> Self {
            Self::spawn_with_speaker_log(capture_writer, playback_renderer, None)
        }

        fn spawn_with_speaker_log(
            mut capture_writer: CaptureWriter,
            mut playback_renderer: PlaybackRenderer,
            speaker_log: Option<Arc<std::sync::Mutex<Vec<f32>>>>,
        ) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let stop_flag = Arc::clone(&stop);
            let (tx, rx) = mpsc::channel::<Vec<f32>>();

            let handle = thread::Builder::new()
                .name("sim-audio-cb".to_owned())
                .spawn(move || {
                    let mut spk_buf = vec![0.0_f32; 240];
                    let mut pending = VecDeque::<f32>::new();
                    while !stop_flag.load(Ordering::Acquire) {
                        while let Ok(samples) = rx.try_recv() {
                            pending.extend(samples);
                        }
                        if pending.len() >= 160 {
                            let mut frame = [0.0_f32; 160];
                            for slot in &mut frame {
                                *slot = pending.pop_front().unwrap_or(0.0_f32);
                            }
                            capture_writer.push_f32(&frame);
                        } else {
                            capture_writer.push_f32(&[0.0_f32; 160]);
                        }
                        playback_renderer.render_interleaved(&mut spk_buf);
                        if let Some(ref log) = speaker_log
                            && let Ok(mut guard) = log.lock()
                        {
                            guard.extend_from_slice(&spk_buf);
                        }
                        thread::sleep(Duration::from_millis(2));
                    }
                })
                .expect("spawn sim audio driver");

            Self {
                stop,
                tx,
                handle: Some(handle),
            }
        }

        fn push_vad_frames(&self, count: usize, amplitude: f32) {
            let samples = ac_tone_samples(count.saturating_mul(512), amplitude);
            self.tx.send(samples).expect("send sim capture samples");
        }

        fn push_utterance(&self, voiced_frames: usize, amplitude: f32, silence_frames: usize) {
            self.push_vad_frames(voiced_frames, amplitude);
            self.push_vad_frames(silence_frames.max(6), 0.0_f32);
        }

        fn stop(mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                h.join().expect("sim audio driver joins cleanly");
            }
        }
    }

    impl Drop for SimAudioDriver {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                drop(h.join());
            }
        }
    }

    fn ac_tone_samples(count: usize, amplitude: f32) -> Vec<f32> {
        if amplitude == 0.0_f32 {
            return vec![0.0_f32; count];
        }
        (0..count)
            .map(|idx| {
                let wrapped =
                    u16::try_from(idx.checked_rem(16_000).unwrap_or(0)).expect("fits u16");
                let phase =
                    core::f32::consts::TAU * 1_000.0_f32 * f32::from(wrapped) / 16_000.0_f32;
                amplitude * phase.sin()
            })
            .collect()
    }

    fn create_split_pipeline() -> (
        voice_engine::DuplexCapture,
        voice_engine::DuplexPlayback,
        Arc<PlaybackShared>,
        SimAudioDriver,
    ) {
        let format = DuplexStreamFormat {
            capture_sample_rate_hz: 16_000,
            capture_channels: 1,
            playback_sample_rate_hz: 24_000,
            playback_channels: 1,
        };
        let DuplexPipelineParts {
            pipeline,
            capture_writer,
            playback_renderer,
        } = DuplexPipeline::create(format, DuplexAudioConfig::default()).expect("pipeline creates");
        let (capture, playback) = pipeline.split();
        let shared = capture.playback_shared();
        let driver = SimAudioDriver::spawn(capture_writer, playback_renderer);
        (capture, playback, shared, driver)
    }

    #[test]
    fn normal_turn_completes_with_full_telemetry_over_duplex_pipeline() {
        let (capture, playback, shared, driver) = create_split_pipeline();
        let (report_tx, report_rx) = mpsc::channel::<TurnReport>();

        let ports = EnginePorts {
            vad: AmplitudeVad::new(512),
            transcriber: FnTranscriber::new(|_, _, _| Ok("Hello voice engine".to_owned())),
            llm: FnLlm::new(|_, msgs, _, on_event| {
                assert_eq!(msgs.len(), 1, "one user message in history");
                assert_eq!(
                    msgs[0].content, "Hello voice engine",
                    "transcript forwarded to LLM"
                );
                on_event(ResponderEvent::TextDelta("Hi there, ".to_owned()));
                on_event(ResponderEvent::TextDelta("nice to meet you.".to_owned()));
                on_event(ResponderEvent::TurnComplete);
                Ok(())
            }),
            tts: FnTts::new(|_, _, _, on_chunk| {
                on_chunk(AudioChunk {
                    pcm: vec![0.25_f32; 720],
                    sample_rate_hz: 24_000,
                });
                Ok(())
            }),
        };

        let handle = VoiceEngine::spawn_split(
            test_engine_config(Some(1)),
            capture,
            playback,
            ports,
            MonotonicClock::new(),
            voice_engine::ChannelTelemetryObserver::new(report_tx),
        )
        .expect("spawn_split succeeds");

        driver.push_utterance(3, 0.25, 3);

        let report = report_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("turn report arrives");
        let summary = handle.join().expect("engine joins cleanly");
        driver.stop();

        assert_eq!(summary.completed_turns, 1, "one completed turn");
        assert_eq!(
            summary.final_state,
            SessionState::Idle,
            "engine returns to Idle"
        );
        assert_eq!(
            report.outcome,
            TurnReportOutcome::Completed,
            "turn outcome is Completed"
        );
        assert!(report.speech_start_ms.is_some(), "speech_start_ms recorded");
        assert!(report.vad_end_ms.is_some(), "vad_end_ms recorded");
        assert!(report.stt_done_ms.is_some(), "stt_done_ms recorded");
        assert!(report.llm_ttft_ms.is_some(), "llm_ttft_ms recorded");
        assert!(report.first_clause_ms.is_some(), "first_clause_ms recorded");
        assert!(report.tts_ttfa_ms.is_some(), "tts_ttfa_ms recorded");
        assert!(
            report.dac_first_sample_ms.is_some(),
            "dac_first_sample_ms recorded"
        );
        assert!(report.mouth_to_ear_ms.is_some(), "mouth_to_ear_ms derived");
        assert_eq!(report.barge_in_cutoff_ms, None, "no barge-in cutoff");
        assert!(shared.is_playback_drained(), "playback ring drained");
    }

    #[test]
    fn overlapped_multi_clause_synthesis_and_playback() {
        let (capture, playback, shared, driver) = create_split_pipeline();
        let shared_for_tts = Arc::clone(&shared);
        let dac_rendered_before_last_clause = Arc::new(AtomicBool::new(false));
        let dac_flag_tts = Arc::clone(&dac_rendered_before_last_clause);
        let clause_count = Arc::new(AtomicUsize::new(0));
        let clause_count_tts = Arc::clone(&clause_count);

        let ports = EnginePorts {
            vad: AmplitudeVad::new(512),
            transcriber: FnTranscriber::new(|_, _, _| Ok("Tell me three things".to_owned())),
            llm: FnLlm::new(|_, _, _, on_event| {
                on_event(ResponderEvent::TextDelta("First clause, ".to_owned()));
                on_event(ResponderEvent::TextDelta("second clause, ".to_owned()));
                on_event(ResponderEvent::TextDelta("third clause.".to_owned()));
                on_event(ResponderEvent::TurnComplete);
                Ok(())
            }),
            tts: FnTts::new(move |turn_id, _clause, _cancel, on_chunk| {
                let idx = clause_count_tts.fetch_add(1, Ordering::AcqRel);
                if idx == 0 {
                    // Emit substantial first clause audio immediately so DAC renders while later clauses run.
                    on_chunk(AudioChunk {
                        pcm: vec![0.3_f32; 2_400],
                        sample_rate_hz: 24_000,
                    });
                } else {
                    // Wait up to 2 s for clause 1 to hit DAC while clause 2/3 is synthesizing.
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while Instant::now() < deadline {
                        if shared_for_tts.last_rendered_turn_id() == Some(turn_id) {
                            dac_flag_tts.store(true, Ordering::Release);
                            break;
                        }
                        thread::sleep(Duration::from_millis(2));
                    }
                    on_chunk(AudioChunk {
                        pcm: vec![0.2_f32; 480],
                        sample_rate_hz: 24_000,
                    });
                }
                Ok(())
            }),
        };

        let handle = VoiceEngine::spawn_split(
            test_engine_config(Some(1)),
            capture,
            playback,
            ports,
            MonotonicClock::new(),
            VecTelemetryObserver::new(),
        )
        .expect("spawn_split succeeds");

        driver.push_utterance(3, 0.25, 3);
        let summary = handle.join().expect("engine joins cleanly");
        driver.stop();

        assert_eq!(summary.completed_turns, 1, "turn completed");
        assert_eq!(
            clause_count.load(Ordering::Acquire),
            3,
            "all three clauses synthesized"
        );
        assert!(
            dac_rendered_before_last_clause.load(Ordering::Acquire),
            "clause 1 must reach DAC before subsequent clauses finish synthesizing"
        );
    }

    #[test]
    fn mid_thinking_barge_in_cancels_turn_and_completes_followup() {
        let (capture, playback, _shared, driver) = create_split_pipeline();
        let (thinking_tx, thinking_rx) = mpsc::channel::<TurnId>();
        let turn1_saw_cancel = Arc::new(AtomicBool::new(false));
        let turn1_saw_cancel_llm = Arc::clone(&turn1_saw_cancel);
        let llm_calls = Arc::new(AtomicUsize::new(0));
        let llm_calls_clone = Arc::clone(&llm_calls);
        let (heard_tx, heard_rx) = mpsc::channel::<Vec<f32>>();

        let ports = EnginePorts {
            vad: AmplitudeVad::new(512),
            transcriber: FnTranscriber::new(move |turn_id, pcm: &[f32], _| {
                heard_tx.send(pcm.to_vec()).expect("record turn audio");
                Ok(format!("turn {}", turn_id.get()))
            }),
            llm: FnLlm::new(move |turn_id, _, cancel, on_event| {
                let call_idx = llm_calls_clone.fetch_add(1, Ordering::AcqRel);
                if call_idx == 0 {
                    thinking_tx.send(turn_id).expect("notify thinking started");
                    let deadline = Instant::now() + Duration::from_secs(3);
                    while Instant::now() < deadline {
                        if cancel.is_cancelled(turn_id) {
                            turn1_saw_cancel_llm.store(true, Ordering::Release);
                            return Err(PortError::Cancelled);
                        }
                        thread::sleep(Duration::from_millis(2));
                    }
                    Ok(())
                } else {
                    on_event(ResponderEvent::TextDelta("Follow-up answer.".to_owned()));
                    on_event(ResponderEvent::TurnComplete);
                    Ok(())
                }
            }),
            tts: FnTts::new(|_, _, _, on_chunk| {
                on_chunk(AudioChunk {
                    pcm: vec![0.25_f32; 480],
                    sample_rate_hz: 24_000,
                });
                Ok(())
            }),
        };

        let handle = VoiceEngine::spawn_split(
            test_engine_config(Some(2)),
            capture,
            playback,
            ports,
            MonotonicClock::new(),
            VecTelemetryObserver::new(),
        )
        .expect("spawn_split succeeds");

        // Turn 1 enters Thinking and stalls in LLM.
        driver.push_utterance(3, 0.25, 3);
        let _turn1 = thinking_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("LLM entered thinking for turn 1");

        // Barge-in speech >= barge_in_speech_threshold (0.7) cancels Turn 1 and becomes Turn 2.
        driver.push_utterance(3, 0.60, 6);

        let summary = handle.join().expect("engine joins cleanly");
        driver.stop();

        assert_eq!(summary.reports.len(), 2, "two turn reports recorded");
        assert_eq!(
            summary.reports[0].outcome,
            TurnReportOutcome::Interrupted,
            "turn 1 interrupted mid-thinking"
        );
        assert!(
            summary.reports[0].barge_in_cutoff_ms.is_some(),
            "barge_in_cutoff_ms recorded on turn 1"
        );
        assert!(
            turn1_saw_cancel.load(Ordering::Acquire),
            "LLM observed ActiveTurnCancel cancellation"
        );
        assert_eq!(
            summary.reports[1].outcome,
            TurnReportOutcome::Completed,
            "follow-up turn 2 completed cleanly"
        );
        let heard: Vec<Vec<f32>> = heard_rx.try_iter().collect();
        assert_eq!(heard.len(), 2, "both turns were transcribed");
        assert!(
            heard[1].starts_with(&heard[0]) && heard[1].len() > heard[0].len(),
            "turn 2 hears turn 1's audio and then what followed"
        );
    }

    #[test]
    fn mid_speaking_barge_in_flushes_epoch_fades_and_records_cutoff() {
        let (capture, playback, shared, driver) = create_split_pipeline();
        let (speaking_tx, speaking_rx) = mpsc::channel::<TurnId>();
        let tts_calls = Arc::new(AtomicUsize::new(0));
        let tts_calls_clone = Arc::clone(&tts_calls);

        let ports = EnginePorts {
            vad: AmplitudeVad::new(512),
            transcriber: FnTranscriber::new(|turn_id, _, _| {
                Ok(format!("utterance {}", turn_id.get()))
            }),
            llm: FnLlm::new(|_, _, _, on_event| {
                on_event(ResponderEvent::TextDelta(
                    "Long spoken response.".to_owned(),
                ));
                on_event(ResponderEvent::TurnComplete);
                Ok(())
            }),
            tts: FnTts::new(move |turn_id, _, cancel, on_chunk| {
                let idx = tts_calls_clone.fetch_add(1, Ordering::AcqRel);
                if idx == 0 {
                    // Stream chunks over ~400 ms until cancelled by barge-in.
                    for chunk_idx in 0..40_usize {
                        if cancel.is_cancelled(turn_id) {
                            return Err(PortError::Cancelled);
                        }
                        on_chunk(AudioChunk {
                            pcm: vec![0.4_f32; 480],
                            sample_rate_hz: 24_000,
                        });
                        if chunk_idx == 1 && speaking_tx.send(turn_id).is_err() {
                            return Err(PortError::Cancelled);
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                on_chunk(AudioChunk {
                    pcm: vec![-0.4_f32; 480],
                    sample_rate_hz: 24_000,
                });
                Ok(())
            }),
        };

        let handle = VoiceEngine::spawn_split(
            test_engine_config(Some(2)),
            capture,
            playback,
            ports,
            MonotonicClock::new(),
            VecTelemetryObserver::new(),
        )
        .expect("spawn_split succeeds");

        driver.push_utterance(3, 0.25, 3);
        let turn1 = speaking_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("turn 1 started speaking");

        // Wait until DAC actually renders Turn 1 before barging in.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if shared.last_rendered_turn_id() == Some(turn1) {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            shared.last_rendered_turn_id(),
            Some(turn1),
            "turn 1 must be playing at DAC before barge-in"
        );

        driver.push_utterance(3, 0.60, 6);

        let summary = handle.join().expect("engine joins cleanly");
        driver.stop();

        assert_eq!(summary.reports.len(), 2, "two turn reports recorded");
        assert_eq!(
            summary.reports[0].outcome,
            TurnReportOutcome::Interrupted,
            "turn 1 interrupted mid-speaking"
        );
        assert!(
            summary.reports[0].barge_in_cutoff_ms.is_some(),
            "turn 1 recorded barge_in_cutoff_ms"
        );
        assert!(
            shared.playback_epoch() >= 2,
            "barge-in flush must bump playback epoch"
        );
        assert_eq!(
            summary.reports[1].outcome,
            TurnReportOutcome::Completed,
            "turn 2 completed after barge-in"
        );
        assert!(
            shared.is_playback_drained(),
            "playback drained after turn 2"
        );
    }

    #[test]
    fn empty_transcript_recovery_returns_to_idle_and_handles_next_turn() {
        let (capture, playback, _shared, driver) = create_split_pipeline();
        let stt_calls = Arc::new(AtomicUsize::new(0));
        let stt_calls_clone = Arc::clone(&stt_calls);
        let (report_tx, report_rx) = mpsc::channel::<TurnReport>();

        let ports = EnginePorts {
            vad: AmplitudeVad::new(512),
            transcriber: FnTranscriber::new(move |_, _, _| {
                let idx = stt_calls_clone.fetch_add(1, Ordering::AcqRel);
                if idx == 0 {
                    Ok("   \t\n ".to_owned())
                } else {
                    Ok("Actual question".to_owned())
                }
            }),
            llm: FnLlm::new(|_, msgs, _, on_event| {
                assert_eq!(
                    msgs.len(),
                    1,
                    "empty transcript must not pollute conversation history"
                );
                on_event(ResponderEvent::TextDelta("Good answer.".to_owned()));
                on_event(ResponderEvent::TurnComplete);
                Ok(())
            }),
            tts: FnTts::new(|_, _, _, on_chunk| {
                on_chunk(AudioChunk {
                    pcm: vec![0.2_f32; 480],
                    sample_rate_hz: 24_000,
                });
                Ok(())
            }),
        };

        let handle = VoiceEngine::spawn_split(
            test_engine_config(Some(2)),
            capture,
            playback,
            ports,
            MonotonicClock::new(),
            voice_engine::ChannelTelemetryObserver::new(report_tx),
        )
        .expect("spawn_split succeeds");

        driver.push_utterance(3, 0.25, 6);
        let first_report = report_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("turn 1 concludes before turn 2 starts");
        assert_eq!(
            first_report.outcome,
            TurnReportOutcome::EmptyTranscript,
            "turn 1 recorded EmptyTranscript"
        );
        driver.push_utterance(3, 0.25, 6);

        let summary = handle.join().expect("engine joins cleanly");
        driver.stop();

        assert_eq!(summary.empty_transcript_turns, 1, "one empty transcript");
        assert_eq!(summary.completed_turns, 1, "one completed turn");
        assert_eq!(
            summary.reports[0].outcome,
            TurnReportOutcome::EmptyTranscript,
            "turn 1 recorded EmptyTranscript"
        );
        assert_eq!(
            summary.reports[1].outcome,
            TurnReportOutcome::Completed,
            "turn 2 recovered and completed"
        );
    }

    #[test]
    fn adapter_error_recovery_across_asr_llm_and_tts_failures() {
        let (capture, playback, _shared, driver) = create_split_pipeline();
        let stt_count = Arc::new(AtomicUsize::new(0));
        let stt_count_clone = Arc::clone(&stt_count);
        let llm_count = Arc::new(AtomicUsize::new(0));
        let llm_count_clone = Arc::clone(&llm_count);
        let tts_count = Arc::new(AtomicUsize::new(0));
        let tts_count_clone = Arc::clone(&tts_count);
        let (report_tx, report_rx) = mpsc::channel::<TurnReport>();

        let ports = EnginePorts {
            vad: AmplitudeVad::new(512),
            transcriber: FnTranscriber::new(move |_, _, _| {
                let idx = stt_count_clone.fetch_add(1, Ordering::AcqRel);
                if idx == 0 {
                    Err(PortError::Failed("asr transient error".to_owned()))
                } else {
                    Ok(format!("prompt {idx}"))
                }
            }),
            llm: FnLlm::new(move |_, _, _, on_event| {
                let idx = llm_count_clone.fetch_add(1, Ordering::AcqRel);
                if idx == 0 {
                    Err(PortError::Unavailable("ollama restarting".to_owned()))
                } else {
                    on_event(ResponderEvent::TextDelta("Reply sentence.".to_owned()));
                    on_event(ResponderEvent::TurnComplete);
                    Ok(())
                }
            }),
            tts: FnTts::new(move |_, _, _, on_chunk| {
                let idx = tts_count_clone.fetch_add(1, Ordering::AcqRel);
                if idx == 0 {
                    Err(PortError::Failed("tts worker crashed".to_owned()))
                } else {
                    on_chunk(AudioChunk {
                        pcm: vec![0.25_f32; 480],
                        sample_rate_hz: 24_000,
                    });
                    Ok(())
                }
            }),
        };

        let handle = VoiceEngine::spawn_split(
            test_engine_config(Some(4)),
            capture,
            playback,
            ports,
            MonotonicClock::new(),
            voice_engine::ChannelTelemetryObserver::new(report_tx),
        )
        .expect("spawn_split succeeds");

        for _ in 0..4_usize {
            driver.push_utterance(3, 0.25, 3);
            let _: TurnReport = report_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("each turn concludes before next utterance");
        }

        let summary = handle.join().expect("engine joins cleanly");
        driver.stop();

        assert_eq!(summary.failed_turns, 3, "three adapter failures recorded");
        assert_eq!(summary.completed_turns, 1, "fourth turn succeeded");
        assert_eq!(
            summary.final_state,
            SessionState::Idle,
            "engine returns to Idle after recovery"
        );
    }

    #[test]
    fn deterministic_wav_replay_end_to_end() {
        // Test both 16 kHz mono and 48 kHz stereo WAV inputs.
        let mut pcm_16k = vec![0.0_f32; 512 * 2];
        pcm_16k.extend(vec![0.3_f32; 512 * 3]);
        let wav_16k = encode_pcm16_wav(&pcm_16k, 16_000, 1).expect("encode 16k wav");

        let mut pcm_48k_stereo = Vec::with_capacity(pcm_16k.len() * 6);
        for &sample in &pcm_16k {
            for _ in 0..3 {
                pcm_48k_stereo.push(sample);
                pcm_48k_stereo.push(sample);
            }
        }
        let wav_48k = encode_pcm16_wav(&pcm_48k_stereo, 48_000, 2).expect("encode 48k stereo wav");

        for wav_bytes in [&wav_16k, &wav_48k] {
            let ports = EnginePorts {
                vad: AmplitudeVad::new(512),
                transcriber: FnTranscriber::new(|_, _, _| Ok("Replay test".to_owned())),
                llm: FnLlm::new(|_, _, _, on_event| {
                    on_event(ResponderEvent::TextDelta("Replay reply.".to_owned()));
                    on_event(ResponderEvent::TurnComplete);
                    Ok(())
                }),
                tts: FnTts::new(|_, _, _, on_chunk| {
                    on_chunk(AudioChunk {
                        pcm: vec![0.2_f32; 480],
                        sample_rate_hz: 24_000,
                    });
                    Ok(())
                }),
            };
            let summary = run_replay_with_ports(
                wav_bytes,
                test_engine_config(None),
                ports,
                MonotonicClock::new(),
                VecTelemetryObserver::new(),
            )
            .expect("replay succeeds");
            assert_eq!(summary.turns.len(), 1, "one turn executed from WAV");
            assert_eq!(
                summary.turns[0].outcome,
                TurnReportOutcome::Completed,
                "replay turn completed"
            );
            assert!(
                summary.turns[0].mouth_to_ear_ms.is_some(),
                "replay recorded mouth_to_ear_ms"
            );
            assert_eq!(
                summary.final_state,
                SessionState::Idle,
                "replay ends in Idle"
            );
            assert!(
                summary.playback_samples_written >= 480,
                "replay recorded playback output"
            );
        }
    }

    #[test]
    fn clean_shutdown_unblocks_active_workers_and_joins_all_threads() {
        // Construct a small-ring DuplexPipeline WITHOUT a playback renderer running so the playback
        // worker blocks in write_playback_with_backpressure, and verify shutdown_and_join returns fast.
        let format = DuplexStreamFormat {
            capture_sample_rate_hz: 16_000,
            capture_channels: 1,
            playback_sample_rate_hz: 24_000,
            playback_channels: 1,
        };
        let audio_cfg = DuplexAudioConfig {
            playback_ring_ms: 40,
            ..DuplexAudioConfig::default()
        };
        let DuplexPipelineParts {
            pipeline,
            mut capture_writer,
            playback_renderer: _unused_renderer,
        } = DuplexPipeline::create(format, audio_cfg).expect("pipeline creates");

        let (tts_started_tx, tts_started_rx) = mpsc::channel::<()>();
        let ports = EnginePorts {
            vad: AmplitudeVad::new(512),
            transcriber: FnTranscriber::new(|_, _, _| Ok("Keep talking".to_owned())),
            llm: FnLlm::new(|_, _, _, on_event| {
                on_event(ResponderEvent::TextDelta("Long output clause.".to_owned()));
                on_event(ResponderEvent::TurnComplete);
                Ok(())
            }),
            tts: FnTts::new(move |_, _, _, on_chunk| {
                if tts_started_tx.send(()).is_err() {
                    return Err(PortError::Cancelled);
                }
                // Push 500 ms (> 40 ms ring) so playback thread enters backpressure wait.
                on_chunk(AudioChunk {
                    pcm: vec![0.3_f32; 12_000],
                    sample_rate_hz: 24_000,
                });
                Ok(())
            }),
        };

        let handle = VoiceEngine::spawn_pipeline(
            test_engine_config(None),
            pipeline,
            ports,
            VecTelemetryObserver::new(),
        )
        .expect("spawn_pipeline succeeds");

        // Keep capture writer alive while feeding one utterance.
        let feeder = thread::spawn(move || {
            capture_writer.push_f32(&vec![0.0_f32; 512 * 2]);
            capture_writer.push_f32(&ac_tone_samples(512 * 3, 0.30));
            capture_writer.push_f32(&vec![0.0_f32; 512 * 6]);
            thread::sleep(Duration::from_millis(100));
            capture_writer
        });

        tts_started_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("TTS started synthesizing");
        thread::sleep(Duration::from_millis(30));

        let started_shutdown = Instant::now();
        let summary = handle
            .shutdown_and_join()
            .expect("shutdown_and_join exits cleanly");
        let elapsed = started_shutdown.elapsed();
        let _kept = feeder.join().expect("feeder joins");

        assert!(
            elapsed < Duration::from_millis(500),
            "shutdown_and_join must unblock playback backpressure and join fast (took {elapsed:?})"
        );
        assert!(
            matches!(
                summary.final_state,
                SessionState::Idle
                    | SessionState::UserSpeaking
                    | SessionState::Thinking { .. }
                    | SessionState::Speaking { .. }
                    | SessionState::WaitingOnBackground { .. }
            ),
            "summary returns valid SessionState"
        );
    }

    fn assert_logged_turns(records: &[SessionLogRecord]) {
        let turns: Vec<&TurnReport> = records
            .iter()
            .filter_map(|rec| match rec {
                SessionLogRecord::Turn { report } => Some(report.as_ref()),
                SessionLogRecord::SessionStart { .. }
                | SessionLogRecord::Transition { .. }
                | SessionLogRecord::McpConnect { .. } => None,
            })
            .collect();
        assert_eq!(turns.len(), 2, "two turn records written to events.jsonl");
        assert_eq!(
            turns[0].outcome,
            TurnReportOutcome::Interrupted,
            "turn 1 logged as Interrupted"
        );
        assert!(
            turns[0].barge_in_cutoff_ms.is_some(),
            "turn 1 logged barge_in_cutoff_ms"
        );
        assert_eq!(
            turns[0].user_transcript.as_deref(),
            Some("Tell me a story"),
            "turn 1 user_transcript logged"
        );
        assert_eq!(
            turns[0].assistant_text.as_deref(),
            Some("Once upon a time, in a quiet town."),
            "turn 1 assistant_text logged"
        );

        assert_eq!(
            turns[1].outcome,
            TurnReportOutcome::Completed,
            "turn 2 logged as Completed"
        );
        assert_eq!(
            turns[1].barge_in_cutoff_ms, None,
            "completed turn 2 has no barge_in_cutoff_ms"
        );
        assert_eq!(
            turns[1].user_transcript.as_deref(),
            Some("What time is it?"),
            "turn 2 user_transcript logged"
        );
        assert_eq!(
            turns[1].assistant_text.as_deref(),
            Some("It is noon."),
            "turn 2 assistant_text logged"
        );
        assert!(
            turns[1].speech_start_ms.is_some()
                && turns[1].vad_end_ms.is_some()
                && turns[1].stt_done_ms.is_some()
                && turns[1].llm_ttft_ms.is_some()
                && turns[1].tts_ttfa_ms.is_some()
                && turns[1].dac_first_sample_ms.is_some(),
            "turn 2 logged all pipeline stage timestamps"
        );
        assert!(
            turns[1].mouth_to_ear_ms.is_some()
                && turns[1].stt_latency_ms.is_some()
                && turns[1].llm_ttft_latency_ms.is_some()
                && turns[1].tts_ttfa_latency_ms.is_some(),
            "turn 2 logged derived latencies"
        );
    }

    fn assert_logged_events(events_path: &std::path::Path) {
        let events_raw = fs::read_to_string(events_path).expect("read events.jsonl");
        let records: Vec<SessionLogRecord> = events_raw
            .lines()
            .map(|line| serde_json::from_str(line).expect("parse events.jsonl line"))
            .collect();

        assert!(
            matches!(
                records.first(),
                Some(SessionLogRecord::SessionStart {
                    schema_version: SESSION_LOG_SCHEMA_VERSION,
                    ollama_model,
                    tts_model,
                    tts_voice,
                    sample_rate_hz: 16_000,
                    ..
                }) if ollama_model == "qwen-log-test"
                    && tts_model == "qwen3-log-test"
                    && tts_voice == "ryan"
            ),
            "events.jsonl begins with matching session_start record"
        );

        let transitions: Vec<(LoggedSessionState, LoggedSessionState)> = records
            .iter()
            .filter_map(|rec| match rec {
                SessionLogRecord::Transition { previous, next, .. } => Some((*previous, *next)),
                SessionLogRecord::SessionStart { .. }
                | SessionLogRecord::Turn { .. }
                | SessionLogRecord::McpConnect { .. } => None,
            })
            .collect();
        assert!(
            transitions.contains(&(LoggedSessionState::Idle, LoggedSessionState::UserSpeaking)),
            "logged Idle -> UserSpeaking transition"
        );
        assert!(
            transitions.contains(&(
                LoggedSessionState::UserSpeaking,
                LoggedSessionState::Thinking { turn_id: 1 }
            )),
            "logged UserSpeaking -> Thinking transition"
        );
        assert!(
            transitions.contains(&(
                LoggedSessionState::Thinking { turn_id: 1 },
                LoggedSessionState::Speaking { turn_id: 1 }
            )),
            "logged Thinking -> Speaking transition"
        );
        assert_eq!(
            transitions.last().map(|(_, next)| *next),
            Some(LoggedSessionState::Idle),
            "final transition returns to Idle"
        );
        assert_logged_turns(&records);
    }

    fn assert_logged_mic_wav_replays(mic_wav_path: &std::path::Path) {
        let decoded = decode_wav_to_16khz_mono(mic_wav_path).expect("decode recorded mic.wav");
        assert_eq!(decoded.source_sample_rate_hz, 16_000, "mic.wav is 16 kHz");
        assert_eq!(decoded.source_channels, 1, "mic.wav is mono");
        assert_eq!(decoded.source_bits_per_sample, 16, "mic.wav is PCM16");
        let peak = decoded
            .pcm_16khz_mono
            .iter()
            .copied()
            .map(f32::abs)
            .fold(0.0_f32, f32::max);
        assert!(
            !decoded.pcm_16khz_mono.is_empty() && peak >= 0.45_f32,
            "mic.wav recorded spoken audio samples (peak={peak})"
        );

        let replay_ports = EnginePorts {
            vad: AmplitudeVad::new(512),
            transcriber: FnTranscriber::new(|_, _, _| Ok("Replayed prompt".to_owned())),
            llm: FnLlm::new(|_, _, _, on_event| {
                on_event(ResponderEvent::TextDelta("Replayed answer.".to_owned()));
                on_event(ResponderEvent::TurnComplete);
                Ok(())
            }),
            tts: FnTts::new(|_, _, _, on_chunk| {
                on_chunk(AudioChunk {
                    pcm: vec![0.2_f32; 480],
                    sample_rate_hz: 24_000,
                });
                Ok(())
            }),
        };
        let replay_summary = run_replay_file_with_ports(
            mic_wav_path,
            test_engine_config(None),
            replay_ports,
            MonotonicClock::new(),
            VecTelemetryObserver::new(),
        )
        .expect("replay mic.wav cleanly");
        assert!(
            !replay_summary.turns.is_empty()
                && replay_summary
                    .turns
                    .iter()
                    .any(|t| t.outcome == TurnReportOutcome::Completed),
            "replaying mic.wav drives completed turn(s)"
        );
        assert_eq!(
            replay_summary.final_state,
            SessionState::Idle,
            "replay ends cleanly in Idle"
        );
    }

    fn build_logging_test_ports(
        speaking_tx: mpsc::Sender<TurnId>,
    ) -> EnginePorts<
        AmplitudeVad,
        impl TranscriberPort + Send + 'static,
        impl LlmClient + Send + 'static,
        impl TtsEngine + Send + 'static,
    > {
        let stt_calls = Arc::new(AtomicUsize::new(0));
        let llm_calls = Arc::new(AtomicUsize::new(0));
        let tts_calls = Arc::new(AtomicUsize::new(0));
        EnginePorts {
            vad: AmplitudeVad::new(512),
            transcriber: FnTranscriber::new(move |_, _, _| {
                if stt_calls.fetch_add(1, Ordering::AcqRel) == 0 {
                    Ok("Tell me a story".to_owned())
                } else {
                    Ok("What time is it?".to_owned())
                }
            }),
            llm: FnLlm::new(move |_, _, _, on_event| {
                let text = if llm_calls.fetch_add(1, Ordering::AcqRel) == 0 {
                    "Once upon a time, in a quiet town."
                } else {
                    "It is noon."
                };
                on_event(ResponderEvent::TextDelta(text.to_owned()));
                on_event(ResponderEvent::TurnComplete);
                Ok(())
            }),
            tts: FnTts::new(move |turn_id, _, cancel, on_chunk| {
                if tts_calls.fetch_add(1, Ordering::AcqRel) == 0 {
                    for chunk_idx in 0..40_usize {
                        if cancel.is_cancelled(turn_id) {
                            return Err(PortError::Cancelled);
                        }
                        on_chunk(AudioChunk {
                            pcm: vec![0.4_f32; 480],
                            sample_rate_hz: 24_000,
                        });
                        if chunk_idx == 1 && speaking_tx.send(turn_id).is_err() {
                            return Err(PortError::Cancelled);
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                } else {
                    on_chunk(AudioChunk {
                        pcm: vec![0.2_f32; 480],
                        sample_rate_hz: 24_000,
                    });
                }
                Ok(())
            }),
        }
    }

    #[test]
    fn session_logging_persists_transitions_turns_barge_in_and_replayable_mic_wav() {
        let dir = tempdir().expect("create tempdir");
        let log = SessionLog::create(
            dir.path(),
            SessionMetadata {
                ollama_model: "qwen-log-test".to_owned(),
                tts_model: "qwen3-log-test".to_owned(),
                tts_voice: "ryan".to_owned(),
                sample_rate_hz: 16_000,
            },
        )
        .expect("create session log");
        let events_path = log.events_path().to_path_buf();
        let mic_wav_path = log.mic_wav_path().to_path_buf();
        let (events_writer, wav_writer) = log.into_parts();

        let (capture, playback, shared, driver) = create_split_pipeline();
        let recording_capture = RecordingCaptureHalf::new(capture, wav_writer);
        assert_eq!(
            recording_capture.capture_sample_rate_hz(),
            16_000,
            "forwards capture_sample_rate_hz"
        );
        assert!(
            recording_capture.consumed_samples().is_some(),
            "forwards consumed_samples"
        );
        assert!(
            !recording_capture.is_capture_eof(),
            "forwards is_capture_eof"
        );

        let observer = SessionLogObserver::new(events_writer, VecTelemetryObserver::new());
        let (speaking_tx, speaking_rx) = mpsc::channel::<TurnId>();
        let ports = build_logging_test_ports(speaking_tx);

        let handle = VoiceEngine::spawn_split(
            test_engine_config(Some(2)),
            recording_capture,
            playback,
            ports,
            MonotonicClock::new(),
            observer,
        )
        .expect("spawn_split succeeds");

        driver.push_utterance(3, 0.25, 3);
        let turn1 = speaking_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("turn 1 starts speaking");
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && shared.last_rendered_turn_id() != Some(turn1) {
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            shared.last_rendered_turn_id(),
            Some(turn1),
            "turn 1 reaches DAC before barge-in"
        );

        driver.push_utterance(3, 0.60, 6);
        let summary = handle.join().expect("engine joins cleanly");
        driver.stop();
        assert_eq!(summary.reports.len(), 2, "two concluded turns logged");

        assert_logged_events(&events_path);
        assert_logged_mic_wav_replays(&mic_wav_path);
    }

    struct RecordingCapture {
        inner: voice_engine::DuplexCapture,
        duck_events: Arc<std::sync::Mutex<Vec<bool>>>,
    }

    impl voice_engine::AudioCaptureHalf for RecordingCapture {
        fn capture_sample_rate_hz(&self) -> u32 {
            self.inner.capture_sample_rate_hz()
        }

        fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError> {
            self.inner.read_capture()
        }

        fn flush_playback(&mut self, turn_id: TurnId) -> Result<(), PortError> {
            self.inner.flush_playback(turn_id)
        }

        fn set_playback_ducked(&mut self, ducked: bool) {
            if let Ok(mut guard) = self.duck_events.lock() {
                guard.push(ducked);
            }
            self.inner.set_playback_ducked(ducked);
        }

        fn last_rendered_turn_id(&self) -> Option<TurnId> {
            self.inner.last_rendered_turn_id()
        }

        fn consumed_samples(&self) -> Option<u64> {
            Some(self.inner.consumed_samples())
        }
    }

    struct RecordedPipeline {
        capture: RecordingCapture,
        playback: voice_engine::DuplexPlayback,
        shared: Arc<PlaybackShared>,
        duck_events: Arc<std::sync::Mutex<Vec<bool>>>,
        speaker_log: Arc<std::sync::Mutex<Vec<f32>>>,
        driver: SimAudioDriver,
    }

    fn create_recorded_split_pipeline() -> RecordedPipeline {
        let format = DuplexStreamFormat {
            capture_sample_rate_hz: 16_000,
            capture_channels: 1,
            playback_sample_rate_hz: 24_000,
            playback_channels: 1,
        };
        let DuplexPipelineParts {
            pipeline,
            capture_writer,
            playback_renderer,
        } = DuplexPipeline::create(format, DuplexAudioConfig::default()).expect("pipeline creates");
        let (capture, playback) = pipeline.split();
        let shared = capture.playback_shared();
        let duck_events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let speaker_log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recording_capture = RecordingCapture {
            inner: capture,
            duck_events: Arc::clone(&duck_events),
        };
        let driver = SimAudioDriver::spawn_with_speaker_log(
            capture_writer,
            playback_renderer,
            Some(Arc::clone(&speaker_log)),
        );
        RecordedPipeline {
            capture: recording_capture,
            playback,
            shared,
            duck_events,
            speaker_log,
            driver,
        }
    }

    fn wait_for_dac_turn(shared: &PlaybackShared, turn_id: TurnId) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            if shared.last_rendered_turn_id() == Some(turn_id) {
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            shared.last_rendered_turn_id(),
            Some(turn_id),
            "turn {} must render at DAC",
            turn_id.get()
        );
    }

    fn two_stage_engine_config(max_turns: usize) -> VoiceEngineConfig {
        let mut cfg = test_engine_config(Some(max_turns));
        cfg.session.pre_roll_frames = 2;
        cfg.session.barge_in_duck_frames = 3;
        cfg.session.barge_in_voiced_frames = 7;
        cfg
    }

    fn has_dip_and_recovery(samples: &[f32]) -> bool {
        let first_full = samples.iter().position(|&s| s >= 0.55);
        let dip = first_full.and_then(|start| {
            samples[start..]
                .iter()
                .position(|&s| s > 0.05 && s <= 0.25)
                .map(|rel| start.saturating_add(rel))
        });
        dip.is_some_and(|dip_idx| samples[dip_idx..].iter().any(|&s| s >= 0.55))
    }

    #[test]
    fn backchannel_ducks_and_recovers_playback_without_interrupting_turn() {
        let rec = create_recorded_split_pipeline();
        let (speaking_tx, speaking_rx) = mpsc::channel::<TurnId>();
        let finish_tts = Arc::new(AtomicBool::new(false));
        let finish_tts_clone = Arc::clone(&finish_tts);

        let ports = EnginePorts {
            vad: AmplitudeVad::new(512),
            transcriber: FnTranscriber::new(|_, _, _| Ok("Tell me a story".to_owned())),
            llm: FnLlm::new(|_, _, _, on_event| {
                on_event(ResponderEvent::TextDelta("Continuous reply.".to_owned()));
                on_event(ResponderEvent::TurnComplete);
                Ok(())
            }),
            tts: FnTts::new(move |turn_id, _, cancel, on_chunk| {
                let mut sent_signal = false;
                while !finish_tts_clone.load(Ordering::Acquire) {
                    if cancel.is_cancelled(turn_id) {
                        return Err(PortError::Cancelled);
                    }
                    on_chunk(AudioChunk {
                        pcm: vec![0.6_f32; 480],
                        sample_rate_hz: 24_000,
                    });
                    if !sent_signal {
                        sent_signal = true;
                        if speaking_tx.send(turn_id).is_err() {
                            return Err(PortError::Cancelled);
                        }
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Ok(())
            }),
        };

        let handle = VoiceEngine::spawn_split(
            two_stage_engine_config(1),
            rec.capture,
            rec.playback,
            ports,
            MonotonicClock::new(),
            VecTelemetryObserver::new(),
        )
        .expect("spawn_split succeeds");

        rec.driver.push_utterance(3, 0.25, 3);
        let turn1 = speaking_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("turn 1 entered TTS");
        wait_for_dac_turn(&rec.shared, turn1);
        thread::sleep(Duration::from_millis(20));

        rec.driver.push_utterance(5, 0.60, 6);

        let wait_start = Instant::now();
        let mut saw_duck_cycle = false;
        let mut saw_dip_and_recovery = false;
        while wait_start.elapsed() < Duration::from_secs(3) {
            if rec
                .duck_events
                .lock()
                .is_ok_and(|g| g.windows(2).any(|w| w == [true, false]))
            {
                saw_duck_cycle = true;
                if rec
                    .speaker_log
                    .lock()
                    .is_ok_and(|samples| has_dip_and_recovery(&samples))
                {
                    saw_dip_and_recovery = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(4));
        }

        finish_tts.store(true, Ordering::Release);
        let summary = handle.join().expect("engine joins cleanly");
        rec.driver.stop();

        assert!(saw_duck_cycle, "observed duck(true) -> unduck(false) cycle");
        assert!(saw_dip_and_recovery, "observed duck dip and full recovery");
        assert_eq!(summary.completed_turns, 1, "turn 1 completed cleanly");
        assert_eq!(
            summary.interrupted_turns, 0,
            "backchannel did not interrupt"
        );
        assert_eq!(
            rec.shared.playback_epoch(),
            1,
            "playback epoch never bumped"
        );
        assert!(!rec.shared.is_playback_ducked(), "ducking cleared");
    }

    fn verify_barge_in_pcm_and_fade(turn2_pcm: &[f32], samples: &[f32]) {
        assert!(
            turn2_pcm.len() >= 11 * 512,
            "Turn 2 preserved pre-roll + 7 barge-in frames (got {} samples)",
            turn2_pcm.len()
        );
        let loud_frames = turn2_pcm
            .as_chunks::<512>()
            .0
            .iter()
            .filter(|f| f.iter().copied().map(f32::abs).fold(0.0_f32, f32::max) >= 0.35)
            .count();
        assert!(
            loud_frames >= 7,
            "expected >= 7 loud frames, got {loud_frames}"
        );

        let turn1_pos = samples.iter().position(|&s| s >= 0.75);
        assert!(turn1_pos.is_some(), "Turn 1 rendered at 0.8 before yield");
        let turn2_pos = turn1_pos.and_then(|pos| {
            samples[pos..]
                .iter()
                .position(|&s| (s + 0.4_f32).abs() < 0.02)
                .map(|rel| pos.saturating_add(rel))
        });
        assert!(turn2_pos.is_some(), "Turn 2 rendered at -0.4 after fade");
        if let (Some(p1), Some(p2)) = (turn1_pos, turn2_pos) {
            assert!(
                samples[p1..p2].iter().any(|&s| s > 0.01 && s < 0.10),
                "Turn 1 yield-faded smoothly toward zero before Turn 2 began"
            );
        }
    }

    #[test]
    #[expect(clippy::too_many_lines, reason = "end-to-end barge-in scenario")]
    fn confirmed_two_stage_barge_in_yield_fades_and_preserves_onset_pcm() {
        let rec = create_recorded_split_pipeline();
        let (speaking_tx, speaking_rx) = mpsc::channel::<TurnId>();
        let tts_calls = Arc::new(AtomicUsize::new(0));
        let tts_calls_clone = Arc::clone(&tts_calls);
        let turn2_pcm = Arc::new(std::sync::Mutex::new(Vec::<f32>::new()));
        let turn2_pcm_clone = Arc::clone(&turn2_pcm);

        let ports = EnginePorts {
            vad: AmplitudeVad::new(512),
            transcriber: FnTranscriber::new(move |turn_id, pcm, _| {
                if turn_id == TurnId::new(2)
                    && let Ok(mut guard) = turn2_pcm_clone.lock()
                {
                    *guard = pcm.to_vec();
                }
                Ok(format!("utterance {}", turn_id.get()))
            }),
            llm: FnLlm::new(|_, _, _, on_event| {
                on_event(ResponderEvent::TextDelta("Spoken response.".to_owned()));
                on_event(ResponderEvent::TurnComplete);
                Ok(())
            }),
            tts: FnTts::new(move |turn_id, _, cancel, on_chunk| {
                let idx = tts_calls_clone.fetch_add(1, Ordering::AcqRel);
                if idx == 0 {
                    let mut sent = false;
                    // Failure-only bound: a missing barge-in fails instead of hanging.
                    let safety_deadline = Instant::now() + Duration::from_secs(20);
                    loop {
                        if cancel.is_cancelled(turn_id) {
                            return Err(PortError::Cancelled);
                        }
                        if Instant::now() >= safety_deadline {
                            return Err(PortError::Failed(
                                "barge-in never cancelled turn 1".to_owned(),
                            ));
                        }
                        on_chunk(AudioChunk {
                            pcm: vec![0.8_f32; 480],
                            sample_rate_hz: 24_000,
                        });
                        if !sent {
                            sent = true;
                            if speaking_tx.send(turn_id).is_err() {
                                return Err(PortError::Cancelled);
                            }
                        }
                    }
                }
                on_chunk(AudioChunk {
                    pcm: vec![-0.4_f32; 480],
                    sample_rate_hz: 24_000,
                });
                Ok(())
            }),
        };

        let mut cfg = two_stage_engine_config(2);
        cfg.playback_write_timeout = Duration::from_secs(5);
        let handle = VoiceEngine::spawn_split(
            cfg,
            rec.capture,
            rec.playback,
            ports,
            MonotonicClock::new(),
            VecTelemetryObserver::new(),
        )
        .expect("spawn_split succeeds");

        rec.driver.push_utterance(3, 0.25, 3);
        let turn1 = speaking_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("turn 1 started speaking");
        wait_for_dac_turn(&rec.shared, turn1);

        rec.driver.push_utterance(8, 0.60, 6);

        let summary = handle.join().expect("engine joins cleanly");
        rec.driver.stop();

        assert_eq!(summary.reports.len(), 2, "two turn reports recorded");
        assert_eq!(
            summary.reports[0].outcome,
            TurnReportOutcome::Interrupted,
            "turn 1 interrupted"
        );
        assert_eq!(
            summary.reports[1].outcome,
            TurnReportOutcome::Completed,
            "turn 2 completed"
        );
        assert!(rec.shared.playback_epoch() >= 2, "barge-in bumped epoch");
        assert!(
            !rec.shared.is_playback_ducked(),
            "ducking cleared after barge-in"
        );
        assert!(rec.shared.is_playback_drained(), "playback drained");
        assert!(
            rec.duck_events
                .lock()
                .expect("duck events lock")
                .contains(&true),
            "ducking activated before barge-in confirmation"
        );
        verify_barge_in_pcm_and_fade(
            &turn2_pcm.lock().expect("turn 2 pcm lock"),
            &rec.speaker_log.lock().expect("speaker log lock"),
        );
    }

    fn build_lexicon_test_ports(
        turn1_canonical: &'static str,
        turn2_canonical: &'static str,
        llm_histories: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
        tts_clauses: Arc<Mutex<Vec<String>>>,
    ) -> EnginePorts<
        AmplitudeVad,
        impl TranscriberPort + Send + 'static,
        impl LlmClient + Send + 'static,
        impl TtsEngine + Send + 'static,
    > {
        let stt_calls = Arc::new(AtomicUsize::new(0));
        let llm_calls = Arc::new(AtomicUsize::new(0));
        EnginePorts {
            vad: AmplitudeVad::new(512),
            transcriber: FnTranscriber::new(move |_, _, _| {
                if stt_calls.fetch_add(1, Ordering::AcqRel) == 0 {
                    Ok("Tell me about Vortac SQL.".to_owned())
                } else {
                    Ok("Summarize that.".to_owned())
                }
            }),
            llm: FnLlm::new(move |_, messages, _, on_event| {
                llm_histories
                    .lock()
                    .expect("lock llm histories")
                    .push(messages.to_vec());
                let reply = if llm_calls.fetch_add(1, Ordering::AcqRel) == 0 {
                    turn1_canonical
                } else {
                    turn2_canonical
                };
                on_event(ResponderEvent::TextDelta(reply.to_owned()));
                on_event(ResponderEvent::TurnComplete);
                Ok(())
            }),
            tts: FnTts::new(move |_, clause_text, _, on_chunk| {
                tts_clauses
                    .lock()
                    .expect("lock tts clauses")
                    .push(clause_text.to_owned());
                on_chunk(AudioChunk {
                    pcm: vec![0.1_f32; 480],
                    sample_rate_hz: 24_000,
                });
                Ok(())
            }),
        }
    }

    #[test]
    fn pronunciation_lexicon_rewrites_tts_clauses_while_preserving_canonical_history_and_reports() {
        let mut pronunciations = BTreeMap::new();
        drop(pronunciations.insert("Vortac".to_owned(), "Vore-tack".to_owned()));
        drop(pronunciations.insert("SQL".to_owned(), "sequel".to_owned()));
        let mut cfg = test_engine_config(Some(2));
        cfg.pronunciation_lexicon = PronunciationLexicon::from_map(&pronunciations);

        let (capture, playback, _shared, driver) = create_split_pipeline();
        let (report_tx, report_rx) = mpsc::channel::<TurnReport>();
        let llm_histories = Arc::new(Mutex::new(Vec::new()));
        let tts_clauses = Arc::new(Mutex::new(Vec::new()));
        let turn1_canonical = "Vortac's SQL engine runs fast. MySQL and SQLite stay untouched.";
        let turn2_canonical = "Vortac uses SQL.";
        let ports = build_lexicon_test_ports(
            turn1_canonical,
            turn2_canonical,
            Arc::clone(&llm_histories),
            Arc::clone(&tts_clauses),
        );

        let handle = VoiceEngine::spawn_split(
            cfg,
            capture,
            playback,
            ports,
            MonotonicClock::new(),
            ChannelTelemetryObserver::new(report_tx),
        )
        .expect("spawn_split succeeds");

        driver.push_utterance(3, 0.25, 4);
        let turn1_report = report_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("turn 1 report arrives");
        assert_eq!(
            turn1_report.assistant_text.as_deref(),
            Some(turn1_canonical),
            "Turn 1 TurnReport preserves canonical assistant_text"
        );

        driver.push_utterance(3, 0.25, 4);
        let turn2_report = report_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("turn 2 report arrives");
        assert_eq!(
            turn2_report.assistant_text.as_deref(),
            Some(turn2_canonical),
            "Turn 2 TurnReport preserves canonical assistant_text"
        );

        let summary = handle.join().expect("engine joins cleanly");
        driver.stop();
        assert_eq!(summary.completed_turns, 2, "both turns completed");
        assert_eq!(summary.reports.len(), 2, "two turn reports recorded");

        let spoken = tts_clauses.lock().expect("lock tts clauses");
        assert!(
            spoken.len() >= 2,
            "TTS synthesized clauses across both turns"
        );
        assert_eq!(
            spoken.join(" "),
            "Vore-tack's sequel engine runs fast. MySQL and SQLite stay untouched. Vore-tack uses sequel.",
            "TTS clauses received phonetic rewrites while leaving MySQL and SQLite untouched"
        );

        let histories = llm_histories.lock().expect("lock llm histories");
        assert_eq!(histories.len(), 2, "LLM called twice");
        assert_eq!(
            histories[1],
            vec![
                ChatMessage {
                    role: ChatRole::User,
                    content: "Tell me about Vortac SQL.".to_owned(),
                },
                ChatMessage {
                    role: ChatRole::Assistant,
                    content: turn1_canonical.to_owned(),
                },
                ChatMessage {
                    role: ChatRole::User,
                    content: "Summarize that.".to_owned(),
                },
            ],
            "Turn 2 LLM history preserves canonical Turn 1 assistant text"
        );
    }

    struct TransitionChannelObserver {
        report_tx: mpsc::Sender<TurnReport>,
        transition_tx: mpsc::Sender<TransitionRecord>,
        transitions: Arc<Mutex<Vec<TransitionRecord>>>,
    }

    impl TransitionChannelObserver {
        fn new(
            report_tx: mpsc::Sender<TurnReport>,
            transition_tx: mpsc::Sender<TransitionRecord>,
            transitions: Arc<Mutex<Vec<TransitionRecord>>>,
        ) -> Self {
            Self {
                report_tx,
                transition_tx,
                transitions,
            }
        }
    }

    impl TelemetryObserver for TransitionChannelObserver {
        fn on_turn_report(&mut self, report: &TurnReport) {
            drop(self.report_tx.send(report.clone()));
        }

        fn on_transition(&mut self, previous: SessionState, next: SessionState, timestamp_ms: u64) {
            let record = TransitionRecord {
                previous,
                next,
                timestamp_ms,
            };
            if let Ok(mut guard) = self.transitions.lock() {
                guard.push(record);
            }
            let _send: Result<(), _> = self.transition_tx.send(record);
        }
    }

    fn wait_for_transition(
        rx: &mpsc::Receiver<TransitionRecord>,
        predicate: impl Fn(TransitionRecord) -> bool,
        timeout: Duration,
        label: &str,
    ) -> TransitionRecord {
        let start = Instant::now();
        loop {
            let remaining = timeout.saturating_sub(start.elapsed());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for transition: {label}"
            );
            match rx.recv_timeout(remaining) {
                Ok(record) if predicate(record) => return record,
                Ok(_) => {}
                Err(err) => panic!("failed waiting for transition ({label}): {err}"),
            }
        }
    }

    struct MonotonicStepClock {
        next_ms: AtomicU64,
    }

    impl MonotonicStepClock {
        const fn new() -> Self {
            Self {
                next_ms: AtomicU64::new(10),
            }
        }
    }

    impl Clock for MonotonicStepClock {
        fn now_ms(&self) -> u64 {
            self.next_ms.fetch_add(10, Ordering::AcqRel)
        }
    }

    fn wait_for_signal_or_cancel(
        cancel: &dyn CancelCheck,
        turn_id: TurnId,
        rx: &mpsc::Receiver<()>,
    ) -> Result<(), PortError> {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if cancel.is_cancelled(turn_id) {
                return Err(PortError::Cancelled);
            }
            if rx.recv_timeout(Duration::from_millis(5)).is_ok() {
                return Ok(());
            }
        }
        Err(PortError::Failed(
            "timed out waiting for test synchronization signal".to_owned(),
        ))
    }

    fn assert_waiting_to_speaking_cycle(
        transitions: &Arc<Mutex<Vec<TransitionRecord>>>,
        tid: TurnId,
    ) {
        let recorded = transitions.lock().expect("lock transitions");
        let pairs: Vec<(SessionState, SessionState)> =
            recorded.iter().map(|r| (r.previous, r.next)).collect();
        assert!(
            pairs.contains(&(
                SessionState::Thinking { turn_id: tid },
                SessionState::WaitingOnBackground { turn_id: tid }
            )),
            "recorded Thinking -> WaitingOnBackground"
        );
        assert!(
            pairs.contains(&(
                SessionState::WaitingOnBackground { turn_id: tid },
                SessionState::Speaking { turn_id: tid }
            )),
            "recorded WaitingOnBackground -> Speaking"
        );
        assert!(
            pairs.contains(&(SessionState::Speaking { turn_id: tid }, SessionState::Idle)),
            "recorded Speaking -> Idle"
        );
    }

    fn is_thinking_to_waiting(rec: TransitionRecord) -> bool {
        matches!(
            (rec.previous, rec.next),
            (
                SessionState::Thinking { .. },
                SessionState::WaitingOnBackground { .. }
            )
        )
    }

    fn is_speaking_to_waiting(rec: TransitionRecord) -> bool {
        matches!(
            (rec.previous, rec.next),
            (
                SessionState::Speaking { .. },
                SessionState::WaitingOnBackground { .. }
            )
        )
    }

    #[test]
    fn silent_segment_done_followup_turn_complete_before_tts_first_audio_completes() {
        let (capture, playback, shared, driver) = create_split_pipeline();
        let (report_tx, report_rx) = mpsc::channel::<TurnReport>();
        let (transition_tx, transition_rx) = mpsc::channel::<TransitionRecord>();
        let transitions = Arc::new(Mutex::new(Vec::new()));
        let (proceed_tx, proceed_rx) = mpsc::channel::<()>();

        let ports = EnginePorts {
            vad: AmplitudeVad::new(512),
            transcriber: FnTranscriber::new(|_, _, _| Ok("Run tool".to_owned())),
            llm: FnLlm::new(move |turn_id, _, cancel, on_event| {
                on_event(ResponderEvent::SegmentDone);
                wait_for_signal_or_cancel(cancel, turn_id, &proceed_rx)?;
                on_event(ResponderEvent::TextDelta(
                    "The tool returned forty-two".to_owned(),
                ));
                on_event(ResponderEvent::TurnComplete);
                Ok(())
            }),
            tts: FnTts::new(|_, _, _, on_chunk| {
                on_chunk(AudioChunk {
                    pcm: vec![0.25_f32; 480],
                    sample_rate_hz: 24_000,
                });
                Ok(())
            }),
        };

        let handle = VoiceEngine::spawn_split(
            test_engine_config(Some(1)),
            capture,
            playback,
            ports,
            MonotonicStepClock::new(),
            TransitionChannelObserver::new(report_tx, transition_tx, Arc::clone(&transitions)),
        )
        .expect("spawn_split succeeds");

        driver.push_utterance(3, 0.25, 3);
        let _: TransitionRecord = wait_for_transition(
            &transition_rx,
            is_thinking_to_waiting,
            Duration::from_secs(5),
            "Thinking -> WaitingOnBackground",
        );
        proceed_tx.send(()).expect("release follow-up response");

        let report = report_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("turn report arrives");
        let summary = handle.join().expect("engine joins cleanly");
        driver.stop();

        assert_eq!(
            report.outcome,
            TurnReportOutcome::Completed,
            "turn outcome is Completed"
        );
        assert_eq!(
            report.assistant_text.as_deref(),
            Some("The tool returned forty-two"),
            "assistant_text matches follow-up response"
        );
        assert_eq!(summary.completed_turns, 1, "one completed turn");
        assert_eq!(
            summary.final_state,
            SessionState::Idle,
            "final session state is Idle"
        );
        assert!(shared.is_playback_drained(), "playback ring drained");
        assert_waiting_to_speaking_cycle(&transitions, TurnId::new(1));
    }

    #[test]
    fn spoken_filler_drains_into_waiting_then_second_segment_re_emits_tts_first_audio() {
        let (capture, playback, shared, driver) = create_split_pipeline();
        let (report_tx, report_rx) = mpsc::channel::<TurnReport>();
        let (transition_tx, transition_rx) = mpsc::channel::<TransitionRecord>();
        let transitions = Arc::new(Mutex::new(Vec::new()));
        let (proceed_tx, proceed_rx) = mpsc::channel::<()>();
        let tts_clauses = Arc::new(Mutex::new(Vec::new()));
        let tts_clauses_clone = Arc::clone(&tts_clauses);

        let ports = EnginePorts {
            vad: AmplitudeVad::new(512),
            transcriber: FnTranscriber::new(|_, _, _| Ok("Check build status".to_owned())),
            llm: FnLlm::new(move |turn_id, _, cancel, on_event| {
                on_event(ResponderEvent::TextDelta("Let me check that.".to_owned()));
                on_event(ResponderEvent::SegmentDone);
                wait_for_signal_or_cancel(cancel, turn_id, &proceed_rx)?;
                on_event(ResponderEvent::TextDelta(
                    " Here is the final answer.".to_owned(),
                ));
                on_event(ResponderEvent::TurnComplete);
                Ok(())
            }),
            tts: FnTts::new(move |_, clause, _, on_chunk| {
                tts_clauses_clone
                    .lock()
                    .expect("lock tts clauses")
                    .push(clause.to_owned());
                on_chunk(AudioChunk {
                    pcm: vec![0.25_f32; 480],
                    sample_rate_hz: 24_000,
                });
                Ok(())
            }),
        };

        let handle = VoiceEngine::spawn_split(
            test_engine_config(Some(1)),
            capture,
            playback,
            ports,
            MonotonicStepClock::new(),
            TransitionChannelObserver::new(report_tx, transition_tx, Arc::clone(&transitions)),
        )
        .expect("spawn_split succeeds");

        driver.push_utterance(3, 0.25, 3);
        let _: TransitionRecord = wait_for_transition(
            &transition_rx,
            is_speaking_to_waiting,
            Duration::from_secs(5),
            "Speaking -> WaitingOnBackground",
        );
        proceed_tx.send(()).expect("release segment 2");

        let report = report_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("turn report arrives");
        let summary = handle.join().expect("engine joins cleanly");
        driver.stop();

        assert_eq!(
            report.outcome,
            TurnReportOutcome::Completed,
            "turn outcome is Completed"
        );
        assert_eq!(
            report.assistant_text.as_deref(),
            Some("Let me check that. Here is the final answer."),
            "assistant_text preserves both segments"
        );
        assert_eq!(
            summary.final_state,
            SessionState::Idle,
            "final session state is Idle"
        );
        assert!(shared.is_playback_drained(), "playback ring drained");
        assert_eq!(
            *tts_clauses.lock().expect("lock tts clauses"),
            vec!["Let me check that.", "Here is the final answer."],
            "both segments synthesized by TTS"
        );
        assert_preserved_initial_tts_ttfa(&transitions, &report, TurnId::new(1));
    }

    fn assert_preserved_initial_tts_ttfa(
        transitions: &Arc<Mutex<Vec<TransitionRecord>>>,
        report: &TurnReport,
        tid: TurnId,
    ) {
        let recorded = transitions.lock().expect("lock transitions");
        let first_speaking = recorded
            .iter()
            .find(|r| {
                r.previous == SessionState::Thinking { turn_id: tid }
                    && r.next == SessionState::Speaking { turn_id: tid }
            })
            .expect("Thinking -> Speaking recorded");
        let second_speaking = recorded
            .iter()
            .find(|r| {
                r.previous == SessionState::WaitingOnBackground { turn_id: tid }
                    && r.next == SessionState::Speaking { turn_id: tid }
            })
            .expect("WaitingOnBackground -> Speaking recorded");
        assert!(
            second_speaking.timestamp_ms > first_speaking.timestamp_ms,
            "segment 2 entered Speaking after segment 1"
        );
        assert_eq!(
            report.tts_ttfa_ms,
            Some(first_speaking.timestamp_ms),
            "first tts_ttfa_ms preserved without overwriting"
        );
        assert_ne!(
            report.tts_ttfa_ms,
            Some(second_speaking.timestamp_ms),
            "segment 2 TtsFirstAudio did not overwrite initial tts_ttfa_ms"
        );
    }

    fn wait_for_playback_drained(shared: &PlaybackShared, turn_id: TurnId) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if shared.last_rendered_turn_id() == Some(turn_id) && shared.is_playback_drained() {
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
        panic!(
            "timed out waiting for turn {} playback drain",
            turn_id.get()
        );
    }

    #[test]
    fn second_segment_queued_before_first_drains_ignores_stale_end_turn_audio_generation() {
        let rec = create_recorded_split_pipeline();
        let (report_tx, report_rx) = mpsc::channel::<TurnReport>();
        let (transition_tx, _transition_rx) = mpsc::channel::<TransitionRecord>();
        let transitions = Arc::new(Mutex::new(Vec::new()));
        let (seg2_tts_entered_tx, seg2_tts_entered_rx) = mpsc::channel::<()>();
        let (allow_seg2_tts_tx, allow_seg2_tts_rx) = mpsc::channel::<()>();
        let allow_seg2_tts_rx = Arc::new(Mutex::new(allow_seg2_tts_rx));
        let tts_clauses = Arc::new(Mutex::new(Vec::new()));
        let tts_clauses_clone = Arc::clone(&tts_clauses);
        let tts_idx = Arc::new(AtomicUsize::new(0));

        let ports = EnginePorts {
            vad: AmplitudeVad::new(512),
            transcriber: FnTranscriber::new(|_, _, _| Ok("Overlapped segments".to_owned())),
            llm: FnLlm::new(|_, _, _, on_event| {
                on_event(ResponderEvent::TextDelta("Checking that now.".to_owned()));
                on_event(ResponderEvent::SegmentDone);
                on_event(ResponderEvent::TextDelta(" Final answer ready".to_owned()));
                on_event(ResponderEvent::TurnComplete);
                Ok(())
            }),
            tts: FnTts::new(move |turn_id, clause, cancel, on_chunk| {
                tts_clauses_clone
                    .lock()
                    .expect("lock tts clauses")
                    .push(clause.to_owned());
                if tts_idx.fetch_add(1, Ordering::AcqRel) == 0 {
                    on_chunk(AudioChunk {
                        pcm: vec![0.4_f32; 720],
                        sample_rate_hz: 24_000,
                    });
                } else {
                    let _sent: Result<(), _> = seg2_tts_entered_tx.send(());
                    let rx = allow_seg2_tts_rx.lock().expect("lock allow_seg2_tts_rx");
                    wait_for_signal_or_cancel(cancel, turn_id, &rx)?;
                    on_chunk(AudioChunk {
                        pcm: vec![-0.5_f32; 720],
                        sample_rate_hz: 24_000,
                    });
                }
                Ok(())
            }),
        };

        let handle = VoiceEngine::spawn_split(
            test_engine_config(Some(1)),
            rec.capture,
            rec.playback,
            ports,
            MonotonicStepClock::new(),
            TransitionChannelObserver::new(report_tx, transition_tx, transitions),
        )
        .expect("spawn_split succeeds");

        rec.driver.push_utterance(3, 0.25, 3);
        seg2_tts_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("segment 2 reached TTS worker");
        wait_for_playback_drained(&rec.shared, TurnId::new(1));
        assert!(
            matches!(
                report_rx.recv_timeout(Duration::from_millis(30)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "stale segment 1 EndTurnAudio must not prematurely finish the turn"
        );
        assert!(
            !handle.is_finished(),
            "engine remains active awaiting segment 2 audio"
        );

        allow_seg2_tts_tx.send(()).expect("release segment 2 TTS");
        let report = report_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("turn report arrives");
        let summary = handle.join().expect("engine joins cleanly");
        rec.driver.stop();

        assert_overlapped_segments_rendered(
            &report,
            summary.final_state,
            &tts_clauses,
            &rec.speaker_log,
        );
    }

    fn assert_overlapped_segments_rendered(
        report: &TurnReport,
        final_state: SessionState,
        tts_clauses: &Arc<Mutex<Vec<String>>>,
        speaker_log: &Arc<Mutex<Vec<f32>>>,
    ) {
        assert_eq!(
            report.outcome,
            TurnReportOutcome::Completed,
            "turn outcome is Completed"
        );
        assert_eq!(
            report.assistant_text.as_deref(),
            Some("Checking that now. Final answer ready"),
            "assistant_text preserves both segments"
        );
        assert_eq!(
            final_state,
            SessionState::Idle,
            "final session state is Idle"
        );
        assert_eq!(
            *tts_clauses.lock().expect("lock tts clauses"),
            vec!["Checking that now.", "Final answer ready"],
            "both segments synthesized"
        );
        let samples = speaker_log.lock().expect("lock speaker log");
        assert!(
            samples.iter().any(|&s| s >= 0.35),
            "segment 1 audio rendered at speaker"
        );
        assert!(
            samples.iter().any(|&s| s <= -0.45),
            "segment 2 audio rendered at speaker"
        );
    }

    #[test]
    fn multiple_consecutive_silent_segment_done_events_then_spoken_answer_completes() {
        let (capture, playback, shared, driver) = create_split_pipeline();
        let (report_tx, report_rx) = mpsc::channel::<TurnReport>();
        let (transition_tx, transition_rx) = mpsc::channel::<TransitionRecord>();
        let transitions = Arc::new(Mutex::new(Vec::new()));
        let (proceed_tx, proceed_rx) = mpsc::channel::<()>();

        let ports = EnginePorts {
            vad: AmplitudeVad::new(512),
            transcriber: FnTranscriber::new(|_, _, _| Ok("Run multiple tools".to_owned())),
            llm: FnLlm::new(move |turn_id, _, cancel, on_event| {
                on_event(ResponderEvent::SegmentDone);
                wait_for_signal_or_cancel(cancel, turn_id, &proceed_rx)?;
                on_event(ResponderEvent::SegmentDone);
                on_event(ResponderEvent::SegmentDone);
                on_event(ResponderEvent::TextDelta(
                    "All three tool calls succeeded.".to_owned(),
                ));
                on_event(ResponderEvent::TurnComplete);
                Ok(())
            }),
            tts: FnTts::new(|_, _, _, on_chunk| {
                on_chunk(AudioChunk {
                    pcm: vec![0.25_f32; 480],
                    sample_rate_hz: 24_000,
                });
                Ok(())
            }),
        };

        let handle = VoiceEngine::spawn_split(
            test_engine_config(Some(1)),
            capture,
            playback,
            ports,
            MonotonicStepClock::new(),
            TransitionChannelObserver::new(report_tx, transition_tx, Arc::clone(&transitions)),
        )
        .expect("spawn_split succeeds");

        driver.push_utterance(3, 0.25, 3);
        let _: TransitionRecord = wait_for_transition(
            &transition_rx,
            is_thinking_to_waiting,
            Duration::from_secs(5),
            "Thinking -> WaitingOnBackground",
        );
        proceed_tx
            .send(())
            .expect("release remaining silent segments and final answer");

        let report = report_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("turn report arrives");
        let summary = handle.join().expect("engine joins cleanly");
        driver.stop();

        assert_eq!(
            report.outcome,
            TurnReportOutcome::Completed,
            "turn outcome is Completed"
        );
        assert_eq!(
            report.assistant_text.as_deref(),
            Some("All three tool calls succeeded."),
            "assistant_text matches final spoken answer"
        );
        assert_eq!(summary.completed_turns, 1, "one completed turn");
        assert_eq!(
            summary.final_state,
            SessionState::Idle,
            "final session state is Idle"
        );
        assert!(shared.is_playback_drained(), "playback ring drained");
        assert_waiting_to_speaking_cycle(&transitions, TurnId::new(1));
    }

    /// What [`PhraseObserver`] saw, in the order the coordinator reported it.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Seen {
        Phrase(HeardPhrase),
        Transition(SessionState, SessionState),
        Report,
    }

    struct PhraseObserver(mpsc::Sender<Seen>);

    impl TelemetryObserver for PhraseObserver {
        fn on_turn_report(&mut self, _report: &TurnReport) {
            drop(self.0.send(Seen::Report));
        }

        fn on_transition(&mut self, previous: SessionState, next: SessionState, _: u64) {
            drop(self.0.send(Seen::Transition(previous, next)));
        }

        fn on_phrase_heard(&mut self, phrase: &HeardPhrase) {
            drop(self.0.send(Seen::Phrase(phrase.clone())));
        }
    }

    /// Playback position shared between the test and both audio halves.
    #[derive(Default)]
    struct Counters {
        enqueued: AtomicU64,
        /// Advanced only by the test.
        consumed: AtomicU64,
        position_reads: AtomicUsize,
        capture_reads: AtomicUsize,
    }

    struct CountedCapture {
        chunks: mpsc::Receiver<AudioChunk>,
        counters: Arc<Counters>,
    }

    impl AudioCaptureHalf for CountedCapture {
        fn capture_sample_rate_hz(&self) -> u32 {
            16_000
        }

        fn read_capture(&mut self) -> Result<Option<AudioChunk>, PortError> {
            let _: usize = self.counters.capture_reads.fetch_add(1, Ordering::AcqRel);
            Ok(self.chunks.try_recv().ok())
        }

        fn flush_playback(&mut self, _turn_id: TurnId) -> Result<(), PortError> {
            Ok(())
        }

        fn consumed_samples(&self) -> Option<u64> {
            Some(self.counters.consumed.load(Ordering::Acquire))
        }
    }

    struct CountedPlayback(Arc<Counters>);

    impl AudioPlaybackHalf for CountedPlayback {
        fn playback_sample_rate_hz(&self) -> u32 {
            24_000
        }

        fn write_playback_slice(
            &mut self,
            _turn_id: TurnId,
            chunk: &AudioChunk,
            _max_wait: Duration,
        ) -> Result<bool, PortError> {
            let len = u64::try_from(chunk.pcm.len()).expect("fits u64");
            let _: u64 = self.0.enqueued.fetch_add(len, Ordering::AcqRel);
            Ok(false)
        }

        fn enqueued_samples(&self) -> Option<u64> {
            let _: usize = self.0.position_reads.fetch_add(1, Ordering::AcqRel);
            Some(self.0.enqueued.load(Ordering::Acquire))
        }
    }

    /// Samples each audible clause puts into playback.
    const CLAUSE_SAMPLES: u64 = 480;

    struct PhraseRig {
        handle: voice_engine::VoiceEngineHandle,
        counters: Arc<Counters>,
        capture: mpsc::Sender<AudioChunk>,
        events: mpsc::Receiver<Seen>,
        seen: Vec<Seen>,
        spoken: Arc<Mutex<Vec<String>>>,
    }

    impl PhraseRig {
        /// Starts an engine whose reply `respond` streams, and speaks one utterance to it.
        /// Clauses containing "Hush" get an empty chunk and no samples.
        fn start(
            lexicon: &BTreeMap<String, String>,
            mut respond: impl FnMut(&mut dyn FnMut(ResponderEvent)) + Send + 'static,
        ) -> Self {
            let counters = Arc::new(Counters::default());
            let (capture, chunks) = mpsc::channel();
            let (event_tx, events) = mpsc::channel();
            let spoken = Arc::new(Mutex::new(Vec::new()));
            let spoken_clone = Arc::clone(&spoken);
            let ports = EnginePorts {
                vad: AmplitudeVad::new(512),
                transcriber: FnTranscriber::new(|_, _, _| Ok("Go on.".to_owned())),
                llm: FnLlm::new(move |_, _, _, on_event| {
                    respond(on_event);
                    Ok(())
                }),
                tts: FnTts::new(move |_, clause, _, on_chunk| {
                    spoken_clone
                        .lock()
                        .expect("lock spoken")
                        .push(clause.to_owned());
                    let samples = if clause.contains("Hush") {
                        0
                    } else {
                        usize::try_from(CLAUSE_SAMPLES).expect("fits usize")
                    };
                    on_chunk(AudioChunk {
                        pcm: vec![0.25_f32; samples],
                        sample_rate_hz: 24_000,
                    });
                    Ok(())
                }),
            };
            let mut config = test_engine_config(None);
            config.pronunciation_lexicon = PronunciationLexicon::from_map(lexicon);
            let handle = VoiceEngine::spawn_split(
                config,
                CountedCapture {
                    chunks,
                    counters: Arc::clone(&counters),
                },
                CountedPlayback(Arc::clone(&counters)),
                ports,
                MonotonicClock::new(),
                PhraseObserver(event_tx),
            )
            .expect("spawn_split succeeds");
            let rig = Self {
                handle,
                counters,
                capture,
                events,
                seen: Vec::new(),
                spoken,
            };
            rig.push_frames(3, 0.25);
            rig.push_frames(6, 0.0);
            rig
        }

        fn replying(reply: &'static str) -> Self {
            Self::start(&BTreeMap::new(), move |on_event| {
                on_event(ResponderEvent::TextDelta(reply.to_owned()));
                on_event(ResponderEvent::TurnComplete);
            })
        }

        fn push_frames(&self, count: usize, amplitude: f32) {
            for _ in 0..count {
                self.capture
                    .send(AudioChunk {
                        pcm: ac_tone_samples(512, amplitude),
                        sample_rate_hz: 16_000,
                    })
                    .expect("push capture frame");
            }
        }

        fn consume(&self, samples: u64) {
            self.counters.consumed.store(samples, Ordering::Release);
        }

        /// Waits until playback has read its position `reads` times: once before each phrase's
        /// first write and once at each end of turn audio. Then waits for the coordinator to
        /// handle what was sent.
        fn wait_until_queued(&self, reads: usize) {
            let start = Instant::now();
            while self.counters.position_reads.load(Ordering::Acquire) < reads {
                assert!(start.elapsed() < Duration::from_secs(5), "audio not queued");
                thread::sleep(Duration::from_millis(1));
            }
            self.settle();
        }

        /// Waits for whole coordinator iterations, so that it has seen the current counters.
        fn settle(&self) {
            // The playback worker may still be between reading its position and sending.
            thread::sleep(Duration::from_millis(20));
            let target = self
                .counters
                .capture_reads
                .load(Ordering::Acquire)
                .saturating_add(3);
            let start = Instant::now();
            while self.counters.capture_reads.load(Ordering::Acquire) < target {
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "coordinator stalled"
                );
                thread::sleep(Duration::from_millis(1));
            }
        }

        fn wait_for(&mut self, label: &str, wanted: impl Fn(&Seen) -> bool) {
            loop {
                let event = self
                    .events
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap_or_else(|err| panic!("waiting for {label}: {err}; {:?}", self.seen));
                let found = wanted(&event);
                self.seen.push(event);
                if found {
                    return;
                }
            }
        }

        fn phrases(&mut self) -> Vec<HeardPhrase> {
            self.seen.extend(self.events.try_iter());
            self.seen
                .iter()
                .filter_map(|event| match event {
                    Seen::Phrase(phrase) => Some(phrase.clone()),
                    Seen::Transition(..) | Seen::Report => None,
                })
                .collect()
        }

        fn texts(&mut self) -> Vec<String> {
            self.phrases().into_iter().map(|p| p.text).collect()
        }

        /// Plays everything, waits for the turn to end and returns the heard texts.
        fn finish(mut self) -> (Vec<Seen>, Vec<HeardPhrase>) {
            self.consume(1_000_000);
            self.wait_for("turn report", |e| *e == Seen::Report);
            let phrases = self.phrases();
            drop(self.handle.shutdown_and_join().expect("engine joins"));
            (self.seen, phrases)
        }
    }

    fn is_phrase(event: &Seen) -> bool {
        matches!(event, Seen::Phrase(_))
    }

    #[test]
    fn a_phrase_is_reported_once_its_first_sample_is_consumed() {
        let mut rig = PhraseRig::replying("The first clause. The second clause.");
        rig.wait_until_queued(3);
        assert_eq!(rig.texts(), Vec::<String>::new(), "nothing consumed yet");

        rig.consume(1);
        rig.wait_for("first phrase", is_phrase);
        rig.consume(CLAUSE_SAMPLES);
        rig.settle();
        assert_eq!(rig.texts(), ["The first clause."]);

        rig.consume(CLAUSE_SAMPLES + 1);
        rig.wait_for("second phrase", is_phrase);
        assert_eq!(rig.texts(), ["The first clause.", "The second clause."]);
        drop(rig.finish());
    }

    #[test]
    fn every_clause_of_a_turn_is_reported_once_in_order_before_speaking_ends() {
        let rig = PhraseRig::replying("Here is one, and two. Then three.");
        rig.wait_until_queued(4);
        let (seen, phrases) = rig.finish();

        let turn_id = TurnId::new(1);
        assert_eq!(
            phrases
                .iter()
                .map(|p| (p.turn_id, p.text.as_str(), p.starts_sentence))
                .collect::<Vec<_>>(),
            [
                (turn_id, "Here is one,", true),
                (turn_id, "and two.", false),
                (turn_id, "Then three.", true),
            ]
        );
        let last_phrase = seen.iter().rposition(is_phrase).expect("a phrase");
        let left_speaking = seen
            .iter()
            .position(|e| matches!(e, Seen::Transition(SessionState::Speaking { .. }, _)))
            .expect("left Speaking");
        assert!(last_phrase < left_speaking, "{seen:?}");
    }

    #[test]
    fn a_heard_phrase_holds_the_text_before_pronunciation_rewrites() {
        let lexicon = BTreeMap::from([("Vortac".to_owned(), "Vore-tack".to_owned())]);
        let rig = PhraseRig::start(&lexicon, |on_event| {
            on_event(ResponderEvent::TextDelta("Vortac is ready.".to_owned()));
            on_event(ResponderEvent::TurnComplete);
        });
        let spoken = Arc::clone(&rig.spoken);
        let (_, phrases) = rig.finish();
        assert_eq!(phrases.len(), 1);
        assert_eq!(phrases[0].text, "Vortac is ready.");
        assert_eq!(
            *spoken.lock().expect("lock spoken"),
            ["Vore-tack is ready."]
        );
    }

    #[test]
    fn phrases_before_and_after_a_segment_end_are_both_reported() {
        let (proceed, proceed_rx) = mpsc::channel::<()>();
        let mut rig = PhraseRig::start(&BTreeMap::new(), move |on_event| {
            on_event(ResponderEvent::TextDelta("Let me check".to_owned()));
            on_event(ResponderEvent::SegmentDone);
            proceed_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("second segment released");
            on_event(ResponderEvent::TextDelta(" Here it is.".to_owned()));
            on_event(ResponderEvent::TurnComplete);
        });
        rig.consume(1_000_000);
        rig.wait_for("waiting on the tool", |e| {
            matches!(
                e,
                Seen::Transition(_, SessionState::WaitingOnBackground { .. })
            )
        });
        assert_eq!(rig.texts(), ["Let me check"]);
        proceed.send(()).expect("release second segment");

        let (_, phrases) = rig.finish();
        assert_eq!(
            phrases
                .iter()
                .map(|p| (p.text.as_str(), p.starts_sentence))
                .collect::<Vec<_>>(),
            [("Let me check", true), ("Here it is.", true)]
        );
    }

    #[test]
    fn a_queued_phrase_cut_off_by_barge_in_is_never_reported() {
        let mut rig = PhraseRig::replying("The first clause. The second clause.");
        rig.wait_until_queued(3);
        rig.consume(1);
        rig.wait_for("first phrase", is_phrase);

        rig.push_frames(4, 0.9);
        rig.wait_for("barge-in", |e| {
            matches!(e, Seen::Transition(SessionState::Speaking { .. }, _))
        });
        rig.consume(1_000_000);
        rig.settle();
        assert_eq!(rig.texts(), ["The first clause."]);
        drop(rig.handle.shutdown_and_join().expect("engine joins"));
    }

    #[test]
    fn a_clause_with_no_audio_is_never_reported() {
        let rig = PhraseRig::replying("Say this. Hush this. Say that.");
        let spoken = Arc::clone(&rig.spoken);
        let (_, phrases) = rig.finish();
        assert_eq!(spoken.lock().expect("lock spoken").len(), 3);
        assert_eq!(
            phrases.iter().map(|p| p.text.as_str()).collect::<Vec<_>>(),
            ["Say this.", "Say that."]
        );
    }
}
