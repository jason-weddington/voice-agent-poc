//! Speaking exact text, without a microphone, speech recognition or a language model.
//!
//! [`PhraseSpeaker`] owns one worker thread and one loaded Qwen3 model. A host asks it to speak a
//! phrase, waits for the complete audio and plays it. This module needs none of the crate's
//! `conversation` feature.

use std::any::Any;
use std::collections::VecDeque;
use std::hash::{BuildHasher, RandomState};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

use voice_core::ports::{AudioChunk, PortError};
use voice_core::{LOUD_ENDING_DB, Language, ending_level_db, trim_trailing_breath};

use crate::tts::MlxTtsConfig;

const SAMPLE_RATE_HZ: u32 = 24_000;

/// Attempts made before a request fails.
const ATTEMPTS: u32 = 3;

// The length limit, in codec frames of 80 ms. Each weight is at least twice what normal speech
// needs, so only a clip that has run away reaches it.
const BASE_FRAMES: usize = 20;
const SPACE_FRAMES: usize = 1;
const LETTER_FRAMES: usize = 2;
const KANA_FRAMES: usize = 4;
const HANGUL_FRAMES: usize = 5;
/// A digit is read as a word, often with a unit such as "thousand".
const DIGIT_FRAMES: usize = 8;
/// One kanji can carry five morae.
const IDEOGRAPH_FRAMES: usize = 10;
/// Punctuation pauses, and symbols such as `%` are read as words.
const SYMBOL_FRAMES: usize = 6;

/// The most frames a clip of `text` may run, never above the checkpoint's `max_new_tokens`.
fn frame_limit(text: &str, max_new_tokens: usize) -> usize {
    text.chars()
        .map(char_frames)
        .fold(BASE_FRAMES, usize::saturating_add)
        .min(max_new_tokens)
}

fn char_frames(c: char) -> usize {
    match c {
        c if c.is_whitespace() => SPACE_FRAMES,
        c if c.is_numeric() => DIGIT_FRAMES,
        '\u{3040}'..='\u{30ff}' | '\u{ff66}'..='\u{ff9f}' => KANA_FRAMES,
        '々'
        | '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{f900}'..='\u{faff}'
        | '\u{20000}'..='\u{3ffff}' => IDEOGRAPH_FRAMES,
        '\u{ac00}'..='\u{d7a3}' => HANGUL_FRAMES,
        c if c.is_alphabetic() => LETTER_FRAMES,
        _ => SYMBOL_FRAMES,
    }
}

/// The model operations the worker needs, so tests can stand in for the real model.
pub(crate) trait PhraseSynthesizer {
    /// The checkpoint's own frame cap.
    fn max_new_tokens(&self) -> usize;

    /// Audio samples in one codec frame.
    fn samples_per_frame(&self) -> usize;

    /// Generates at most `max_frames` frames of speech, stopping early when `stop` is set.
    fn synthesize(
        &mut self,
        text: &str,
        language: Language,
        seed: u64,
        max_frames: usize,
        stop: &Arc<AtomicBool>,
    ) -> Result<Vec<f32>, PortError>;
}

/// What a [`PhraseSpeaker`] is doing with its model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhraseSpeakerState {
    /// Finding or downloading the model, loading it and warming it up. Requests wait.
    Preparing,
    /// The model is loaded.
    Ready,
    /// Startup failed, with its message. Every request fails.
    Failed(String),
}

/// One request's cancel flag and result.
#[derive(Debug, Default)]
struct Slot {
    stop: Arc<AtomicBool>,
    result: Mutex<Option<Result<AudioChunk, PortError>>>,
    done: Condvar,
}

impl Slot {
    /// Records the result unless the request already has one.
    fn finish(&self, result: Result<AudioChunk, PortError>) {
        let mut slot = lock(&self.result);
        if slot.is_none() {
            *slot = Some(result);
            self.done.notify_all();
        }
    }

    fn cancel(&self) {
        self.stop.store(true, Ordering::Release);
        self.finish(Err(PortError::Cancelled));
    }
}

#[derive(Debug)]
struct Job {
    text: String,
    language: Language,
    slot: Arc<Slot>,
}

#[derive(Debug)]
struct Queue {
    state: PhraseSpeakerState,
    startup_error: Option<PortError>,
    waiting: VecDeque<Job>,
    running: Option<Arc<Slot>>,
    closed: bool,
}

#[derive(Debug)]
struct Shared {
    queue: Mutex<Queue>,
    changed: Condvar,
}

impl Shared {
    fn fail_startup(&self, error: PortError) {
        let mut queue = lock(&self.queue);
        let message = match &error {
            PortError::Failed(message) | PortError::Unavailable(message) => message.clone(),
            PortError::Cancelled | PortError::AuthRefused(_) | PortError::UnknownModel(_) => {
                error.to_string()
            }
        };
        queue.state = PhraseSpeakerState::Failed(message);
        for job in queue.waiting.drain(..) {
            job.slot.finish(Err(error.clone()));
        }
        queue.startup_error = Some(error);
    }

    /// Blocks until there is a request to run, or returns `None` once the speaker is dropped.
    fn next_job(&self) -> Option<Job> {
        let mut queue = lock(&self.queue);
        loop {
            if queue.closed {
                return None;
            }
            match queue.waiting.pop_front() {
                Some(job) if job.slot.stop.load(Ordering::Acquire) => {}
                Some(job) => {
                    queue.running = Some(Arc::clone(&job.slot));
                    return Some(job);
                }
                None => {
                    queue = self
                        .changed
                        .wait(queue)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn panicked(what: &str, payload: &(dyn Any + Send)) -> PortError {
    let detail = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message");
    PortError::Failed(format!("{what} panicked: {detail}"))
}

/// The worker thread: starts the model, then serves requests until the speaker is dropped.
fn run<S: PhraseSynthesizer>(shared: &Shared, startup: impl FnOnce() -> Result<S, PortError>) {
    let started = catch_unwind(AssertUnwindSafe(startup))
        .unwrap_or_else(|payload| Err(panicked("speech startup", payload.as_ref())));
    let mut synthesizer = match started {
        Ok(synthesizer) => synthesizer,
        Err(error) => return shared.fail_startup(error),
    };
    lock(&shared.queue).state = PhraseSpeakerState::Ready;
    let mut seed = RandomState::new().hash_one(0_u8);
    while let Some(job) = shared.next_job() {
        let result = catch_unwind(AssertUnwindSafe(|| {
            generate(&mut synthesizer, &job, &mut seed)
        }))
        .unwrap_or_else(|payload| Err(panicked("speech synthesis", payload.as_ref())));
        lock(&shared.queue).running = None;
        job.slot.finish(result);
    }
}

/// Returns the first good clip, one that ends by itself and quietly, with any trailing breath
/// trimmed. When no attempt is good, returns the clip with the quietest ending among those that
/// ended by themselves, and fails if there is none. A synthesis error ends the attempts.
fn generate(
    synthesizer: &mut impl PhraseSynthesizer,
    job: &Job,
    seed: &mut u64,
) -> Result<AudioChunk, PortError> {
    let max_frames = frame_limit(&job.text, synthesizer.max_new_tokens());
    let capped_samples = max_frames.saturating_mul(synthesizer.samples_per_frame());
    let cancelled = || job.slot.stop.load(Ordering::Acquire);
    // The loud-ending clip to fall back on, with its ending level.
    let mut held: Option<(f32, Vec<f32>)> = None;
    for _ in 0..ATTEMPTS {
        if cancelled() {
            return Err(PortError::Cancelled);
        }
        *seed = seed.wrapping_add(1);
        let take =
            synthesizer.synthesize(&job.text, job.language, *seed, max_frames, &job.slot.stop);
        if cancelled() {
            return Err(PortError::Cancelled);
        }
        let pcm = match take {
            Ok(pcm) => pcm,
            Err(error) => return held.map(|(_, pcm)| finished(pcm)).ok_or(error),
        };
        if pcm.is_empty() || pcm.len() >= capped_samples {
            continue;
        }
        let ending = ending_level_db(&pcm, SAMPLE_RATE_HZ);
        if ending < LOUD_ENDING_DB {
            return Ok(finished(pcm));
        }
        if held.as_ref().is_none_or(|(quietest, _)| ending < *quietest) {
            held = Some((ending, pcm));
        }
    }
    held.map(|(_, pcm)| finished(pcm)).ok_or_else(|| {
        PortError::Failed(format!(
            "no clip ended by itself within {max_frames} frames in {ATTEMPTS} attempts"
        ))
    })
}

/// The audio a request returns for an accepted take.
fn finished(pcm: Vec<f32>) -> AudioChunk {
    AudioChunk {
        pcm: trim_trailing_breath(pcm, SAMPLE_RATE_HZ),
        sample_rate_hz: SAMPLE_RATE_HZ,
    }
}

/// Speaks exact text with a local Qwen3 model, one request at a time in the order asked.
///
/// The text is spoken as given: no pronunciation lexicon and no rewriting. A result is always the
/// complete clip, never a stream, because each take is judged once it is whole. Each request has a
/// length limit based on its text, and a clip that reaches it did not end by itself and is thrown
/// away. A clip that ends too loud, with [`voice_core::ending_level_db`] at
/// [`voice_core::LOUD_ENDING_DB`] or higher, is also tried again. Both are retried with a new seed
/// within the same three attempts. When no attempt is good, the request returns the clip with the
/// quietest ending among those that ended by themselves, so a returned clip can still end abruptly;
/// if none ended by itself, the request fails, so the host can fall back. Quiet sound after the
/// last word, such as a breath, is trimmed from the clip that is returned.
///
/// Dropping the speaker cancels every unfinished request. Dropping a ready speaker also waits for
/// the worker to end and release the model; dropping one that is still preparing does not wait.
///
/// Speech needs macOS on Apple silicon; elsewhere the state becomes
/// [`PhraseSpeakerState::Failed`].
///
/// ```no_run
/// use voice_core::Language;
/// use voice_core::ports::PortError;
/// use voice_engine::{MlxTtsConfig, PhraseSpeaker};
///
/// fn main() -> Result<(), PortError> {
///     let speaker = PhraseSpeaker::start(MlxTtsConfig::default());
///     let request = speaker.speak("駅はどこですか？", Language::Japanese)?;
///     let audio = request.wait()?;
///     assert_eq!(audio.sample_rate_hz, 24_000);
///     // Play `audio.pcm`, mono samples in -1.0..=1.0.
///     Ok(())
/// }
/// ```
#[derive(Debug)]
pub struct PhraseSpeaker {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl PhraseSpeaker {
    /// Starts the speech worker and returns at once.
    ///
    /// The worker finds or downloads the model, loads it and warms it up; [`Self::state`] reports
    /// progress and any failure, including an invalid `config`.
    #[must_use]
    pub fn start(config: MlxTtsConfig) -> Self {
        Self::start_with(move || load(config))
    }

    fn start_with<S: PhraseSynthesizer>(
        startup: impl FnOnce() -> Result<S, PortError> + Send + 'static,
    ) -> Self {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                state: PhraseSpeakerState::Preparing,
                startup_error: None,
                waiting: VecDeque::new(),
                running: None,
                closed: false,
            }),
            changed: Condvar::new(),
        });
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("phrase-speech".to_owned())
            .spawn(move || run(&worker_shared, startup))
            .map_err(|error| {
                shared.fail_startup(PortError::Failed(format!("start speech thread: {error}")));
            })
            .ok();
        Self { shared, worker }
    }

    /// Returns what the speaker is doing now.
    #[must_use]
    pub fn state(&self) -> PhraseSpeakerState {
        lock(&self.shared.queue).state.clone()
    }

    /// Queues `text` to be spoken in `language`.
    ///
    /// A request made while the speaker is preparing runs once it is ready. If startup failed, the
    /// returned request fails with the startup error.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Failed`] when `text` is empty or only whitespace.
    pub fn speak(&self, text: &str, language: Language) -> Result<PhraseRequest, PortError> {
        if text.trim().is_empty() {
            return Err(PortError::Failed(
                "PhraseSpeaker text must not be blank".to_owned(),
            ));
        }
        let slot = Arc::new(Slot::default());
        let mut queue = lock(&self.shared.queue);
        if let Some(error) = &queue.startup_error {
            slot.finish(Err(error.clone()));
        } else {
            queue.waiting.push_back(Job {
                text: text.to_owned(),
                language,
                slot: Arc::clone(&slot),
            });
            self.shared.changed.notify_all();
        }
        Ok(PhraseRequest { slot })
    }
}

impl Drop for PhraseSpeaker {
    fn drop(&mut self) {
        let preparing = {
            let mut queue = lock(&self.shared.queue);
            queue.closed = true;
            if let Some(running) = queue.running.take() {
                running.cancel();
            }
            for job in queue.waiting.drain(..) {
                job.slot.cancel();
            }
            self.shared.changed.notify_all();
            queue.state == PhraseSpeakerState::Preparing
        };
        // Model loading cannot be interrupted, so a preparing worker is left to end by itself.
        if let Some(worker) = self.worker.take()
            && !preparing
        {
            // The worker catches panics, so a failed join has nothing left to report.
            drop(worker.join());
        }
    }
}

/// One phrase a [`PhraseSpeaker`] was asked to speak.
///
/// Dropping the request does not cancel it.
#[derive(Debug)]
pub struct PhraseRequest {
    slot: Arc<Slot>,
}

impl PhraseRequest {
    /// Blocks until the request finishes and returns the complete 24 kHz mono audio.
    ///
    /// # Errors
    ///
    /// Returns [`PortError::Cancelled`] if the request was cancelled or the speaker dropped, and
    /// otherwise the error that stopped startup or synthesis.
    pub fn wait(&self) -> Result<AudioChunk, PortError> {
        let mut result = lock(&self.slot.result);
        loop {
            if let Some(result) = result.as_ref() {
                return result.clone();
            }
            result = self
                .slot
                .done
                .wait(result)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Cancels the request, waking [`Self::wait`] with [`PortError::Cancelled`].
    ///
    /// Safe to call from another thread while one is waiting. A finished request keeps its result.
    pub fn cancel(&self) {
        self.slot.cancel();
    }
}

#[cfg(target_os = "macos")]
fn load(config: MlxTtsConfig) -> Result<crate::tts::NativeQwen3Tts, PortError> {
    // Each request carries its own language; this one only serves the warm-up phrase.
    let tts = crate::tts::NativeQwen3Tts::load(config, Language::English, Vec::new())?;
    tts.warm_up()?;
    Ok(tts)
}

/// Stands in for the model where there is none; no value of it can exist.
#[cfg(not(target_os = "macos"))]
enum NoSynthesizer {}

#[cfg(not(target_os = "macos"))]
impl PhraseSynthesizer for NoSynthesizer {
    fn max_new_tokens(&self) -> usize {
        match *self {}
    }

    fn samples_per_frame(&self) -> usize {
        match *self {}
    }

    fn synthesize(
        &mut self,
        _text: &str,
        _language: Language,
        _seed: u64,
        _max_frames: usize,
        _stop: &Arc<AtomicBool>,
    ) -> Result<Vec<f32>, PortError> {
        match *self {}
    }
}

#[cfg(not(target_os = "macos"))]
#[expect(
    clippy::needless_pass_by_value,
    reason = "same signature as the macOS loader, which keeps the config"
)]
fn load(config: MlxTtsConfig) -> Result<NoSynthesizer, PortError> {
    config.validate()?;
    Err(PortError::Failed(
        "speech needs macOS on Apple silicon".to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::{Duration, Instant};

    use super::*;

    /// Long enough codec frames for a clip that ends quietly to stay under the length limit.
    const PER_FRAME: usize = 128;
    const PATIENCE: Duration = Duration::from_secs(10);

    #[derive(Debug, Clone, PartialEq)]
    struct Call {
        text: String,
        language: Language,
        seed: u64,
        max_frames: usize,
    }

    type Script = Box<dyn FnMut(&Call, &AtomicBool) -> Result<Vec<f32>, PortError> + Send>;

    /// A synthesizer that records its calls and answers from a script.
    struct Fake {
        calls: Sender<Call>,
        script: Script,
        samples_per_frame: usize,
        /// Disconnects when the fake is dropped.
        _alive: Sender<()>,
    }

    impl PhraseSynthesizer for Fake {
        fn max_new_tokens(&self) -> usize {
            8_192
        }

        fn samples_per_frame(&self) -> usize {
            self.samples_per_frame
        }

        fn synthesize(
            &mut self,
            text: &str,
            language: Language,
            seed: u64,
            max_frames: usize,
            stop: &Arc<AtomicBool>,
        ) -> Result<Vec<f32>, PortError> {
            let call = Call {
                text: text.to_owned(),
                language,
                seed,
                max_frames,
            };
            drop(self.calls.send(call.clone()));
            (self.script)(&call, stop)
        }
    }

    struct Probe {
        calls: Receiver<Call>,
        alive: Receiver<()>,
    }

    impl Probe {
        fn call(&self) -> Call {
            self.calls.recv_timeout(PATIENCE).expect("synthesizer call")
        }

        fn dropped(&self) -> bool {
            matches!(
                self.alive.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Disconnected)
            )
        }
    }

    fn fake(
        script: impl FnMut(&Call, &AtomicBool) -> Result<Vec<f32>, PortError> + Send + 'static,
    ) -> (Fake, Probe) {
        let (calls, call_log) = channel();
        let (alive, alive_log) = channel();
        let fake = Fake {
            calls,
            script: Box::new(script),
            samples_per_frame: PER_FRAME,
            _alive: alive,
        };
        let probe = Probe {
            calls: call_log,
            alive: alive_log,
        };
        (fake, probe)
    }

    fn speaker(
        script: impl FnMut(&Call, &AtomicBool) -> Result<Vec<f32>, PortError> + Send + 'static,
    ) -> (PhraseSpeaker, Probe) {
        let (fake, probe) = fake(script);
        (PhraseSpeaker::start_with(move || Ok(fake)), probe)
    }

    fn speaker_with_frames(
        samples_per_frame: usize,
        script: impl FnMut(&Call, &AtomicBool) -> Result<Vec<f32>, PortError> + Send + 'static,
    ) -> (PhraseSpeaker, Probe) {
        let (mut fake, probe) = fake(script);
        fake.samples_per_frame = samples_per_frame;
        (PhraseSpeaker::start_with(move || Ok(fake)), probe)
    }

    /// A clip that ends by itself and quietly: 10 ms of sound, then 10 ms about 34 dB below it,
    /// too short a tail for trimming to cut.
    fn quiet() -> Vec<f32> {
        clip(0.01)
    }

    /// Like [`quiet`], with the last 10 ms at `ending` against a 0.5 start.
    fn clip(ending: f32) -> Vec<f32> {
        let mut pcm = vec![0.5; 240];
        pcm.resize(480, ending);
        pcm.resize(720, ending);
        pcm
    }

    /// A speaker whose startup stays held until the returned sender gives its outcome.
    fn held_speaker() -> (PhraseSpeaker, Sender<Result<(), PortError>>, Probe) {
        let (release, held) = channel::<Result<(), PortError>>();
        let (fake, probe) = fake(|_, _| Ok(quiet()));
        let speaker = PhraseSpeaker::start_with(move || {
            held.recv().expect("startup outcome")?;
            Ok(fake)
        });
        (speaker, release, probe)
    }

    fn settled_state(speaker: &PhraseSpeaker) -> PhraseSpeakerState {
        let started = Instant::now();
        loop {
            let state = speaker.state();
            if state != PhraseSpeakerState::Preparing {
                return state;
            }
            assert!(started.elapsed() < PATIENCE, "startup never finished");
            thread::yield_now();
        }
    }

    fn say(speaker: &PhraseSpeaker, text: &str) -> PhraseRequest {
        speaker.speak(text, Language::English).expect("request")
    }

    /// Runs until the request is stopped, as a long generation would.
    fn run_until_stopped(stop: &AtomicBool) {
        let started = Instant::now();
        while !stop.load(Ordering::Acquire) {
            assert!(started.elapsed() < PATIENCE, "never stopped");
            thread::yield_now();
        }
    }

    #[test]
    fn start_returns_while_preparing_and_becomes_ready() {
        let (speaker, release, _probe) = held_speaker();
        assert_eq!(speaker.state(), PhraseSpeakerState::Preparing);
        release.send(Ok(())).expect("release");
        assert_eq!(settled_state(&speaker), PhraseSpeakerState::Ready);
    }

    #[test]
    fn requests_made_while_preparing_complete_once_ready() {
        let (speaker, release, _probe) = held_speaker();
        let request = say(&speaker, "Hello.");
        release.send(Ok(())).expect("release");
        assert_eq!(request.wait().expect("audio").pcm, quiet());
    }

    #[test]
    fn startup_failure_reaches_the_state_and_every_request() {
        let (speaker, release, _probe) = held_speaker();
        let early = say(&speaker, "Hello.");
        let error = PortError::Failed("no checkpoint".to_owned());
        release.send(Err(error.clone())).expect("release");
        assert_eq!(early.wait(), Err(error.clone()));
        assert_eq!(
            settled_state(&speaker),
            PhraseSpeakerState::Failed("no checkpoint".to_owned())
        );
        assert_eq!(say(&speaker, "Again.").wait(), Err(error));
    }

    #[test]
    fn startup_panic_is_a_failed_state() {
        let speaker =
            PhraseSpeaker::start_with(|| -> Result<Fake, PortError> { panic!("bad weights") });
        let request = say(&speaker, "Hello.");
        assert!(matches!(request.wait(), Err(PortError::Failed(message))
            if message.contains("bad weights")));
        assert!(
            matches!(settled_state(&speaker), PhraseSpeakerState::Failed(message)
            if message.contains("bad weights"))
        );
    }

    #[test]
    fn a_finished_request_returns_the_complete_audio_at_24_khz() {
        let samples: Vec<f32> = (0_u8..64).map(|n| f32::from(n) / 100.0).collect();
        let produced = samples.clone();
        let (speaker, _probe) = speaker(move |_, _| Ok(produced.clone()));
        let audio = say(&speaker, "Hello there.").wait().expect("audio");
        assert_eq!(audio.pcm, samples);
        assert_eq!(audio.sample_rate_hz, 24_000);
    }

    #[test]
    fn blank_text_is_rejected_by_name() {
        let (speaker, _probe) = speaker(|_, _| Ok(quiet()));
        for blank in ["", "   ", "\n\t", "\u{3000}"] {
            assert!(
                matches!(speaker.speak(blank, Language::English),
                    Err(PortError::Failed(message)) if message.contains("text must not be blank")),
                "{blank:?}"
            );
        }
    }

    #[test]
    fn text_and_language_reach_the_synthesizer_unchanged() {
        let (speaker, probe) = speaker(|_, _| Ok(quiet()));
        let text = "  駅は、どこ… ですか？！ (MLX 3.5%)  ";
        let japanese = speaker.speak(text, Language::Japanese).expect("request");
        let french = speaker.speak("Où ?", Language::French).expect("request");
        drop(japanese.wait().expect("Japanese audio"));
        drop(french.wait().expect("French audio"));
        let first = probe.call();
        assert_eq!(first.text.as_bytes(), text.as_bytes());
        assert_eq!(first.language, Language::Japanese);
        let second = probe.call();
        assert_eq!(second.text, "Où ?");
        assert_eq!(second.language, Language::French);
    }

    #[test]
    fn cancelling_a_waiting_request_skips_it() {
        let (release, held) = channel::<()>();
        let (speaker, probe) = speaker(move |call, _| {
            if call.text == "first" {
                held.recv().expect("release");
            }
            Ok(quiet())
        });
        let first = say(&speaker, "first");
        assert_eq!(probe.call().text, "first");
        let second = say(&speaker, "second");
        thread::scope(|scope| {
            drop(scope.spawn(|| second.cancel()));
            assert_eq!(second.wait(), Err(PortError::Cancelled));
        });
        release.send(()).expect("release");
        drop(first.wait().expect("first audio"));
        drop(say(&speaker, "third").wait().expect("third audio"));
        assert_eq!(probe.call().text, "third", "second never ran");
    }

    #[test]
    fn cancelling_a_running_request_stops_it_and_the_next_succeeds() {
        let (speaker, probe) = speaker(|call, stop| {
            if call.text == "long" {
                run_until_stopped(stop);
            }
            Ok(quiet())
        });
        let running = say(&speaker, "long");
        assert_eq!(probe.call().text, "long");
        thread::scope(|scope| {
            drop(scope.spawn(|| running.cancel()));
            assert_eq!(running.wait(), Err(PortError::Cancelled));
        });
        drop(say(&speaker, "next").wait().expect("next audio"));
    }

    #[test]
    fn cancelling_a_finished_request_keeps_its_audio() {
        let (speaker, _probe) = speaker(|_, _| Ok(quiet()));
        let request = say(&speaker, "Hello.");
        let audio = request.wait().expect("audio");
        request.cancel();
        assert_eq!(request.wait(), Ok(audio));
    }

    #[test]
    fn dropping_a_ready_speaker_ends_the_worker_and_cancels_requests() {
        let (speaker, probe) = speaker(|_, stop| {
            run_until_stopped(stop);
            Ok(quiet())
        });
        let running = say(&speaker, "running");
        drop(probe.call());
        let waiting = say(&speaker, "waiting");
        assert_eq!(settled_state(&speaker), PhraseSpeakerState::Ready);
        drop(speaker);
        assert!(
            probe.dropped(),
            "drop returns after the synthesizer is gone"
        );
        assert_eq!(running.wait(), Err(PortError::Cancelled));
        assert_eq!(waiting.wait(), Err(PortError::Cancelled));
    }

    #[test]
    fn dropping_a_preparing_speaker_does_not_wait_for_startup() {
        let (speaker, release, probe) = held_speaker();
        let request = say(&speaker, "Hello.");
        drop(speaker);
        assert_eq!(request.wait(), Err(PortError::Cancelled));
        assert!(!probe.dropped(), "startup is still held");
        release.send(Ok(())).expect("release");
        assert_eq!(
            probe.alive.recv_timeout(PATIENCE),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected),
            "the detached worker drops the synthesizer"
        );
    }

    #[test]
    fn a_capped_clip_is_retried_with_a_new_seed() {
        let mut attempts = 0_u8;
        let (speaker, probe) = speaker(move |call, _| {
            attempts = attempts.saturating_add(1);
            let capped = call.max_frames.saturating_mul(PER_FRAME);
            let len = if attempts < 3 {
                capped
            } else {
                capped.saturating_sub(1)
            };
            // Loud until the last 30 ms, which is too short a tail for trimming to cut.
            let mut pcm = vec![0.5; len.saturating_sub(720)];
            pcm.resize(len, 0.01);
            Ok(pcm)
        });
        let audio = say(&speaker, "word").wait().expect("third clip");
        let calls = [probe.call(), probe.call(), probe.call()];
        let [first, second, third] = &calls;
        assert_eq!(
            audio.pcm.len(),
            third.max_frames.saturating_mul(PER_FRAME).saturating_sub(1)
        );
        assert!(first.seed != second.seed && second.seed != third.seed && first.seed != third.seed);
        assert!(probe.calls.try_recv().is_err());
    }

    /// A clip of `len` samples: a loud start, then a tail about 34 dB below it.
    fn breathy(len: usize) -> Vec<f32> {
        let mut pcm = vec![0.5; 480];
        pcm.resize(len, 0.01);
        pcm
    }

    #[test]
    fn an_accepted_clip_is_returned_trimmed() {
        // "word" may run 28 frames; four samples each is far too short to hold a 60 ms tail, so
        // this fake uses long codec frames.
        let (speaker, _probe) = speaker_with_frames(1_920, |_, _| Ok(breathy(9_600)));
        let audio = say(&speaker, "word").wait().expect("audio");
        assert_eq!(audio.pcm, trim_trailing_breath(breathy(9_600), 24_000));
        assert!(audio.pcm.len() < 9_600);
    }

    #[test]
    fn the_run_on_check_judges_the_untrimmed_length() {
        let mut attempts = 0_u8;
        let (speaker, probe) = speaker_with_frames(1_920, move |call, _| {
            attempts = attempts.saturating_add(1);
            let capped = call.max_frames.saturating_mul(1_920);
            Ok(breathy(if attempts == 1 { capped } else { 9_600 }))
        });
        let audio = say(&speaker, "word").wait().expect("second clip");
        assert_eq!(audio.pcm, trim_trailing_breath(breathy(9_600), 24_000));
        let capped = probe.call().max_frames.saturating_mul(1_920);
        assert!(trim_trailing_breath(breathy(capped), 24_000).len() < capped);
        drop(probe.call());
        assert!(probe.calls.try_recv().is_err());
    }

    #[test]
    fn three_capped_clips_fail_the_request() {
        let (speaker, probe) =
            speaker(|call, _| Ok(vec![0.5; call.max_frames.saturating_mul(PER_FRAME)]));
        assert!(matches!(say(&speaker, "word").wait(),
            Err(PortError::Failed(message)) if message.contains("3 attempts")));
        assert_eq!(probe.calls.try_iter().count(), 3);
    }

    /// A speaker that answers its calls from `takes`, in order.
    fn takes(takes: [Result<Vec<f32>, PortError>; 3]) -> (PhraseSpeaker, Probe) {
        let mut takes = VecDeque::from(takes);
        speaker(move |_, _| takes.pop_front().expect("no more than three calls"))
    }

    #[test]
    fn a_take_that_ends_too_loud_is_tried_again() {
        let good = clip(0.02);
        let (speaker, probe) = takes([Ok(clip(0.5)), Ok(good.clone()), Ok(quiet())]);
        assert_eq!(say(&speaker, "word").wait().expect("audio").pcm, good);
        assert_ne!(probe.call().seed, probe.call().seed);
        assert!(probe.calls.try_recv().is_err());
    }

    #[test]
    fn a_take_that_ends_quietly_is_returned_at_once() {
        let (speaker, probe) = takes([Ok(quiet()), Ok(clip(0.5)), Ok(clip(0.5))]);
        assert_eq!(say(&speaker, "word").wait().expect("audio").pcm, quiet());
        drop(probe.call());
        assert!(probe.calls.try_recv().is_err());
    }

    #[test]
    fn with_no_good_take_the_quietest_ending_is_returned() {
        let quietest = clip(0.1);
        let (speaker, probe) = takes([Ok(clip(0.4)), Ok(quietest.clone()), Ok(clip(0.3))]);
        assert_eq!(say(&speaker, "word").wait().expect("audio").pcm, quietest);
        assert_eq!(probe.calls.try_iter().count(), 3);
    }

    #[test]
    fn a_loud_ending_take_is_returned_when_the_others_run_on() {
        let loud = clip(0.5);
        let produced = loud.clone();
        let mut attempts = 0_u8;
        let (speaker, probe) = speaker(move |call, _| {
            attempts = attempts.saturating_add(1);
            Ok(if attempts == 2 {
                produced.clone()
            } else {
                vec![0.5; call.max_frames.saturating_mul(PER_FRAME)]
            })
        });
        assert_eq!(say(&speaker, "word").wait().expect("audio").pcm, loud);
        assert_eq!(probe.calls.try_iter().count(), 3);
    }

    #[test]
    fn an_error_after_a_loud_ending_take_returns_that_take() {
        let error = PortError::Failed("decoder failed".to_owned());
        let (speaker, probe) = takes([Ok(clip(0.5)), Err(error), Ok(quiet())]);
        assert_eq!(say(&speaker, "word").wait().expect("audio").pcm, clip(0.5));
        assert_eq!(probe.calls.try_iter().count(), 2);
    }

    #[test]
    fn cancelling_during_a_retry_does_not_return_the_held_take() {
        let (seen, results) = channel();
        let mut attempts = 0_u8;
        let (mut synthesizer, _probe) = fake(move |_, stop| {
            attempts = attempts.saturating_add(1);
            if attempts == 1 {
                return Ok(clip(0.5));
            }
            stop.store(true, Ordering::Release);
            seen.send(attempts).expect("report");
            Err(PortError::Cancelled)
        });
        // `generate` itself, because cancelling a request records its result before the worker's.
        let job = Job {
            text: "word".to_owned(),
            language: Language::English,
            slot: Arc::new(Slot::default()),
        };
        assert_eq!(
            generate(&mut synthesizer, &job, &mut 0),
            Err(PortError::Cancelled)
        );
        assert_eq!(results.try_iter().collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn the_ending_is_judged_before_trimming_and_the_fallback_is_trimmed() {
        // 40 ms of tone, then 100 ms at 75 dB below it.
        let mut take = vec![0.5; 960];
        take.resize(3_360, 0.5 * 10.0_f32.powf(-75.0 / 20.0));
        let produced = take.clone();
        let (speaker, probe) = speaker_with_frames(1_920, move |_, _| Ok(produced.clone()));
        let audio = say(&speaker, "word").wait().expect("audio");
        assert_eq!(audio.pcm, trim_trailing_breath(take.clone(), 24_000));
        assert!(audio.pcm.len() < take.len());
        assert_eq!(probe.calls.try_iter().count(), 3);
    }

    #[test]
    fn a_synthesis_error_or_panic_fails_only_that_request() {
        let (speaker, _probe) = speaker(|call, _| match call.text.as_str() {
            "error" => Err(PortError::Failed("decoder failed".to_owned())),
            "panic" => panic!("decoder exploded"),
            _ => Ok(quiet()),
        });
        assert_eq!(
            say(&speaker, "error").wait(),
            Err(PortError::Failed("decoder failed".to_owned()))
        );
        assert!(matches!(say(&speaker, "panic").wait(),
            Err(PortError::Failed(message)) if message.contains("decoder exploded")));
        drop(say(&speaker, "fine").wait().expect("next audio"));
    }

    #[test]
    fn the_length_limit_grows_with_the_text() {
        let samples = [
            "志",
            "ねこ",
            "The train leaves at nine.",
            "Room 1204, 3.5% off.",
        ];
        assert_eq!(
            samples.map(|text| frame_limit(text, 8_192)),
            [30, 28, 70, 109]
        );
        for text in samples {
            let mut previous = 0;
            for end in text.char_indices().map(|(index, c)| index + c.len_utf8()) {
                let limit = frame_limit(text.get(..end).expect("prefix"), 8_192);
                assert!(limit >= previous, "{text}");
                previous = limit;
            }
            assert_eq!(frame_limit(text, 25), 25, "capped by the checkpoint");
        }
        assert_eq!(frame_limit(&"長".repeat(10_000), 8_192), 8_192);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn speech_needs_macos() {
        let speaker = PhraseSpeaker::start(MlxTtsConfig::default());
        assert!(matches!(say(&speaker, "Hello.").wait(),
            Err(PortError::Failed(message)) if message.contains("speech needs macOS")));
        assert!(
            matches!(settled_state(&speaker), PhraseSpeakerState::Failed(message)
            if message.contains("speech needs macOS"))
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires a Qwen3 CustomVoice checkpoint and Metal"]
    fn stock_checkpoint_speaks_a_japanese_sentence() {
        let path = std::env::var("QWEN3_TTS_MODEL_DIR").expect("checkpoint directory");
        let speaker = PhraseSpeaker::start(MlxTtsConfig::for_model(&path, None));
        let text = "今日はとてもいい天気ですから、公園へ散歩に行きましょう。";
        let audio = speaker
            .speak(text, Language::Japanese)
            .expect("request")
            .wait()
            .expect("Japanese audio");
        assert!(audio.pcm.iter().all(|sample| sample.is_finite()));
        assert!(audio.pcm.iter().any(|sample| sample.abs() > 0.01));
        // 80 ms frames of 1920 samples.
        let limit = frame_limit(text, usize::MAX).saturating_mul(1_920);
        assert!(
            (24_000..limit).contains(&audio.pcm.len()),
            "{} samples, limit {limit}",
            audio.pcm.len()
        );
    }
}
