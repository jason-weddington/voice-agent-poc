//! Pure, deterministic duplex turn-taking state machine.

use std::collections::VecDeque;

use crate::clause::ClauseSplitter;
use crate::config::{ConfigError, SessionConfig};
use crate::ports::{Clock, EventSink};
use crate::types::{
    ConversationHistory, ResponderEvent, SessionAction, SessionEvent, SessionState, TurnId,
    TurnOutcome, TurnTimings,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponseProgress {
    Streaming,
    SegmentClosing,
    TurnCompleting,
}

#[derive(Debug, Clone, PartialEq)]
struct ActiveTurn {
    turn_id: TurnId,
    pending_user_text: Option<String>,
    assistant_text: String,
    progress: ResponseProgress,
    audio_pending: bool,
    timings: TurnTimings,
    /// The utterance audio, held while the speaker can still carry on into the next turn.
    kept_pcm: Option<Vec<f32>>,
}

impl ActiveTurn {
    fn new(
        turn_id: TurnId,
        speech_start_ms: Option<u64>,
        vad_end_ms: Option<u64>,
        pcm: Option<Vec<f32>>,
    ) -> Self {
        Self {
            kept_pcm: pcm,
            turn_id,
            pending_user_text: None,
            assistant_text: String::new(),
            progress: ResponseProgress::Streaming,
            audio_pending: false,
            timings: TurnTimings {
                speech_start_ms,
                vad_end_ms,
                ..TurnTimings::default()
            },
        }
    }
}

/// Deterministic duplex turn-taking state machine with pre-roll, barge-in, and clause streaming.
#[derive(Debug, Clone)]
pub struct Session {
    config: SessionConfig,
    state: SessionState,
    last_turn_id: TurnId,
    pre_roll: VecDeque<Vec<f32>>,
    streak_frames: VecDeque<Vec<f32>>,
    streak_first_ms: Option<u64>,
    playback_ducked: bool,
    utterance_pcm: Vec<f32>,
    silence_frames: usize,
    speaking_start_ms: Option<u64>,
    active_turn: Option<ActiveTurn>,
    clause_splitter: ClauseSplitter,
    history: ConversationHistory,
    last_timings: Option<TurnTimings>,
}

impl Session {
    /// Creates a new [`Session`] in [`SessionState::Idle`] after validating `config`.
    ///
    /// # Errors
    ///
    /// Propagates any [`ConfigError`] from [`SessionConfig::validate`].
    pub fn new(config: SessionConfig) -> Result<Self, ConfigError> {
        config.validate()?;
        Ok(Self::from_validated(config))
    }

    /// Creates a new [`Session`] using [`SessionConfig::default`].
    #[must_use]
    pub fn with_default_config() -> Self {
        Self::from_validated(SessionConfig::default())
    }

    fn from_validated(config: SessionConfig) -> Self {
        Self {
            config,
            state: SessionState::Idle,
            last_turn_id: TurnId::new(0),
            pre_roll: VecDeque::with_capacity(config.pre_roll_frames),
            streak_frames: VecDeque::new(),
            streak_first_ms: None,
            playback_ducked: false,
            utterance_pcm: Vec::new(),
            silence_frames: 0,
            speaking_start_ms: None,
            active_turn: None,
            clause_splitter: ClauseSplitter::from_validated(config.clause),
            history: ConversationHistory::new(config.max_history_turns),
            last_timings: None,
        }
    }

    /// Returns the active [`SessionConfig`].
    #[must_use]
    pub const fn config(&self) -> SessionConfig {
        self.config
    }

    /// Returns the current [`SessionState`].
    #[must_use]
    pub const fn state(&self) -> SessionState {
        self.state
    }

    /// Returns the bounded [`ConversationHistory`] of completed exchanges.
    #[must_use]
    pub const fn history(&self) -> &ConversationHistory {
        &self.history
    }

    /// Returns the [`TurnTimings`] recorded for the most recently finished turn, if any.
    #[must_use]
    pub const fn last_timings(&self) -> Option<TurnTimings> {
        self.last_timings
    }

    /// Processes one external [`SessionEvent`] synchronously and returns resulting [`SessionAction`] commands.
    pub fn handle_event<C: Clock, S: EventSink>(
        &mut self,
        event: SessionEvent,
        clock: &C,
        sink: &mut S,
    ) -> Vec<SessionAction> {
        match event {
            SessionEvent::SayText { text } => self.handle_supplied_text(text, false, clock, sink),
            SessionEvent::SubmitUserText { text } => {
                self.handle_supplied_text(text, true, clock, sink)
            }
            SessionEvent::VadFrame {
                samples,
                speech_prob,
            } => self.handle_vad_frame(samples, speech_prob, clock, sink),
            SessionEvent::TranscriptReady { turn_id, text } => {
                self.handle_transcript_ready(turn_id, text, clock, sink)
            }
            SessionEvent::Responder { turn_id, event } => {
                self.handle_responder(turn_id, event, clock, sink)
            }
            SessionEvent::TtsFirstAudio { turn_id } => {
                self.handle_tts_first_audio(turn_id, clock, sink)
            }
            SessionEvent::DacFirstSample { turn_id } => {
                self.handle_dac_first_sample(turn_id, clock)
            }
            SessionEvent::PlaybackDrained { turn_id } => {
                self.handle_playback_drained(turn_id, clock, sink)
            }
            SessionEvent::TurnFailed { turn_id, reason: _ } => {
                self.handle_turn_failed(turn_id, clock, sink)
            }
        }
    }

    fn handle_supplied_text<C: Clock, S: EventSink>(
        &mut self,
        text: String,
        user_turn: bool,
        clock: &C,
        sink: &mut S,
    ) -> Vec<SessionAction> {
        if text.trim().is_empty() || self.state == SessionState::UserSpeaking {
            return Vec::new();
        }
        let Some(turn_id) = self.last_turn_id.checked_next() else {
            return Vec::new();
        };
        let mut actions = Vec::new();
        if let Some(previous) = self.state.active_turn_id() {
            self.clear_ducking_action(previous, &mut actions);
            let timings = self.take_active_timings();
            self.last_timings = Some(timings);
            self.clause_splitter.reset();
            actions.extend([
                SessionAction::CancelTurn { turn_id: previous },
                SessionAction::FlushPlayback { turn_id: previous },
                SessionAction::TurnFinished {
                    turn_id: previous,
                    outcome: TurnOutcome::Interrupted,
                    timings,
                },
            ]);
        }

        self.last_turn_id = turn_id;
        self.active_turn = Some(ActiveTurn::new(turn_id, None, None, None));
        self.transition(SessionState::Thinking { turn_id }, clock.now_ms(), sink);
        if user_turn {
            actions.extend(self.start_response(turn_id, text));
        } else {
            actions.extend(self.handle_text_delta(turn_id, &text, false, clock));
            actions.extend(self.handle_turn_complete(turn_id, clock, sink));
        }
        actions
    }

    fn handle_vad_frame<C: Clock, S: EventSink>(
        &mut self,
        samples: Vec<f32>,
        speech_prob: f32,
        clock: &C,
        sink: &mut S,
    ) -> Vec<SessionAction> {
        if samples.len() != self.config.frame_samples {
            return Vec::new();
        }

        match self.state {
            SessionState::Idle => {
                self.handle_idle_vad(samples, speech_prob, clock, sink);
                Vec::new()
            }
            SessionState::UserSpeaking => {
                self.handle_user_speaking_vad(&samples, speech_prob, clock, sink)
            }
            SessionState::Thinking { turn_id }
            | SessionState::Speaking { turn_id }
            | SessionState::WaitingOnBackground { turn_id } => {
                self.handle_active_turn_vad(turn_id, samples, speech_prob, clock, sink)
            }
        }
    }

    fn handle_idle_vad<C: Clock, S: EventSink>(
        &mut self,
        samples: Vec<f32>,
        speech_prob: f32,
        clock: &C,
        sink: &mut S,
    ) {
        if is_voiced(speech_prob, self.config.vad_speech_threshold) {
            let first_ms = self.record_streak_frame(samples, clock);
            if self.streak_frames.len() >= self.config.onset_voiced_frames {
                self.streak_first_ms = None;
                let confirm_ms = if self.config.onset_voiced_frames == 1 {
                    first_ms
                } else {
                    clock.now_ms()
                };
                self.seed_utterance_from_pre_roll_and_streak(Vec::new());
                self.silence_frames = 0;
                self.speaking_start_ms = Some(first_ms);
                self.transition(SessionState::UserSpeaking, confirm_ms, sink);
            }
        } else {
            self.fold_streak_into_pre_roll();
            self.push_pre_roll(samples);
        }
    }

    fn handle_user_speaking_vad<C: Clock, S: EventSink>(
        &mut self,
        samples: &[f32],
        speech_prob: f32,
        clock: &C,
        sink: &mut S,
    ) -> Vec<SessionAction> {
        self.utterance_pcm.extend_from_slice(samples);
        if is_voiced(speech_prob, self.config.vad_speech_threshold) {
            self.silence_frames = 0;
            return Vec::new();
        }

        self.silence_frames = self.silence_frames.saturating_add(1);
        if self.silence_frames < self.config.silence_hysteresis_frames {
            return Vec::new();
        }

        let now_ms = clock.now_ms();
        self.silence_frames = 0;
        let speech_start_ms = self.speaking_start_ms.take();
        let pcm = core::mem::take(&mut self.utterance_pcm);

        if let Some(turn_id) = self.last_turn_id.checked_next() {
            self.last_turn_id = turn_id;
            self.active_turn = Some(ActiveTurn::new(
                turn_id,
                speech_start_ms,
                Some(now_ms),
                Some(pcm.clone()),
            ));
            self.transition(SessionState::Thinking { turn_id }, now_ms, sink);
            vec![SessionAction::TranscribeUtterance {
                turn_id,
                pcm,
                sample_rate_hz: self.config.sample_rate_hz,
            }]
        } else {
            self.transition(SessionState::Idle, now_ms, sink);
            Vec::new()
        }
    }

    fn handle_active_turn_vad<C: Clock, S: EventSink>(
        &mut self,
        turn_id: TurnId,
        samples: Vec<f32>,
        speech_prob: f32,
        clock: &C,
        sink: &mut S,
    ) -> Vec<SessionAction> {
        if !is_voiced(speech_prob, self.config.barge_in_speech_threshold) {
            self.fold_streak_into_pre_roll();
            self.push_pre_roll(samples);
            let mut actions = Vec::new();
            self.clear_ducking_action(turn_id, &mut actions);
            return actions;
        }

        let first_ms = self.record_streak_frame(samples, clock);
        if self.streak_frames.len() < self.config.barge_in_voiced_frames {
            if matches!(self.state, SessionState::Speaking { .. })
                && !self.playback_ducked
                && self.streak_frames.len() >= self.config.barge_in_duck_frames
            {
                self.playback_ducked = true;
                return vec![SessionAction::SetPlaybackDucking {
                    turn_id,
                    ducked: true,
                }];
            }
            return Vec::new();
        }

        self.playback_ducked = false;
        self.streak_first_ms = None;
        let confirm_ms = if self.config.barge_in_voiced_frames == 1 {
            first_ms
        } else {
            clock.now_ms()
        };

        // Present only if the speaker carried on before the reply could be heard or acted on.
        let kept_pcm = self.active_turn.as_mut().and_then(|a| a.kept_pcm.take());
        let mut timings = self.take_active_timings();
        timings.barge_in_cutoff_ms = confirm_ms.checked_sub(first_ms);
        self.last_timings = Some(timings);
        self.clause_splitter.reset();
        self.speaking_start_ms = if kept_pcm.is_some() {
            timings.speech_start_ms
        } else {
            Some(first_ms)
        };
        self.seed_utterance_from_pre_roll_and_streak(kept_pcm.unwrap_or_default());
        self.silence_frames = 0;
        self.transition(SessionState::UserSpeaking, confirm_ms, sink);

        vec![
            SessionAction::CancelTurn { turn_id },
            SessionAction::FlushPlayback { turn_id },
            SessionAction::TurnFinished {
                turn_id,
                outcome: TurnOutcome::Interrupted,
                timings,
            },
        ]
    }

    fn handle_transcript_ready<C: Clock, S: EventSink>(
        &mut self,
        turn_id: TurnId,
        text: String,
        clock: &C,
        sink: &mut S,
    ) -> Vec<SessionAction> {
        let Some(active) = self.active_turn.as_mut() else {
            return Vec::new();
        };
        if active.turn_id != turn_id
            || !matches!(self.state, SessionState::Thinking { .. })
            || active.pending_user_text.is_some()
        {
            return Vec::new();
        }

        let now_ms = clock.now_ms();
        active.timings.stt_done_ms = Some(now_ms);
        if text.trim().is_empty() {
            let timings = self.finish_turn_to_idle(now_ms, sink);
            return vec![SessionAction::TurnFinished {
                turn_id,
                outcome: TurnOutcome::EmptyTranscript,
                timings,
            }];
        }

        self.start_response(turn_id, text)
    }

    fn start_response(&mut self, turn_id: TurnId, text: String) -> Vec<SessionAction> {
        let messages = self.history.messages_with_pending_user(text.as_str());
        if let Some(active) = self.active_turn.as_mut() {
            active.pending_user_text = Some(text);
        }
        vec![SessionAction::StartResponse { turn_id, messages }]
    }

    fn handle_responder<C: Clock, S: EventSink>(
        &mut self,
        turn_id: TurnId,
        event: ResponderEvent,
        clock: &C,
        sink: &mut S,
    ) -> Vec<SessionAction> {
        match event {
            ResponderEvent::TextDelta(delta) => {
                self.handle_text_delta(turn_id, &delta, true, clock)
            }
            ResponderEvent::ToolCall {
                id,
                name,
                arguments_json,
            } => {
                if self.state.active_turn_id() != Some(turn_id) {
                    return Vec::new();
                }
                // Joining this turn's audio into the next would ask for the action twice.
                if let Some(active) = self.active_turn.as_mut() {
                    active.kept_pcm = None;
                }
                vec![SessionAction::InvokeTool {
                    turn_id,
                    id,
                    name,
                    arguments_json,
                }]
            }
            ResponderEvent::SegmentDone => self.handle_segment_done(turn_id, clock, sink),
            ResponderEvent::TurnComplete => self.handle_turn_complete(turn_id, clock, sink),
        }
    }

    fn handle_text_delta<C: Clock>(
        &mut self,
        turn_id: TurnId,
        delta: &str,
        from_model: bool,
        clock: &C,
    ) -> Vec<SessionAction> {
        let Some(active) = self.active_turn.as_mut().filter(|a| a.turn_id == turn_id) else {
            return Vec::new();
        };

        let clauses = self.clause_splitter.push(delta);
        active.assistant_text.push_str(delta);
        let need_ttft = from_model && active.timings.llm_ttft_ms.is_none();
        let need_first_clause = !clauses.is_empty() && active.timings.first_clause_ms.is_none();
        if need_ttft || need_first_clause {
            let now_ms = clock.now_ms();
            if need_ttft {
                active.timings.llm_ttft_ms = Some(now_ms);
            }
            if need_first_clause {
                active.timings.first_clause_ms = Some(now_ms);
            }
        }

        let mut actions = Vec::with_capacity(clauses.len());
        for clause in clauses {
            active.audio_pending = true;
            actions.push(SessionAction::SpeakClause {
                turn_id,
                text: clause.text,
                starts_sentence: clause.starts_sentence,
            });
        }
        actions
    }

    fn handle_segment_done<C: Clock, S: EventSink>(
        &mut self,
        turn_id: TurnId,
        clock: &C,
        sink: &mut S,
    ) -> Vec<SessionAction> {
        let Some(active) = self.active_turn.as_mut().filter(|a| a.turn_id == turn_id) else {
            return Vec::new();
        };
        active.kept_pcm = None;
        let mut actions = flush_trailing_clause(&mut self.clause_splitter, active, turn_id, clock);
        if active.audio_pending {
            active.progress = ResponseProgress::SegmentClosing;
        } else {
            active.progress = ResponseProgress::Streaming;
            if self.state != (SessionState::WaitingOnBackground { turn_id }) {
                let now_ms = clock.now_ms();
                self.transition(SessionState::WaitingOnBackground { turn_id }, now_ms, sink);
                self.clear_ducking_action(turn_id, &mut actions);
            }
        }
        actions.shrink_to_fit();
        actions
    }

    fn handle_turn_complete<C: Clock, S: EventSink>(
        &mut self,
        turn_id: TurnId,
        clock: &C,
        sink: &mut S,
    ) -> Vec<SessionAction> {
        let Some(active) = self.active_turn.as_mut().filter(|a| a.turn_id == turn_id) else {
            return Vec::new();
        };
        let mut actions = flush_trailing_clause(&mut self.clause_splitter, active, turn_id, clock);
        if active.audio_pending {
            active.progress = ResponseProgress::TurnCompleting;
            return actions;
        }

        let now_ms = clock.now_ms();
        let timings = self.complete_active_turn(now_ms, sink);
        self.clear_ducking_action(turn_id, &mut actions);
        actions.push(SessionAction::TurnFinished {
            turn_id,
            outcome: TurnOutcome::Completed,
            timings,
        });
        actions
    }

    fn handle_tts_first_audio<C: Clock, S: EventSink>(
        &mut self,
        turn_id: TurnId,
        clock: &C,
        sink: &mut S,
    ) -> Vec<SessionAction> {
        let Some(active) = self.active_turn.as_mut().filter(|a| a.turn_id == turn_id) else {
            return Vec::new();
        };
        active.kept_pcm = None;
        let will_transition = matches!(
            self.state,
            SessionState::Thinking { .. } | SessionState::WaitingOnBackground { .. }
        );
        let need_ts = active.timings.tts_ttfa_ms.is_none();
        if need_ts || will_transition {
            let now_ms = clock.now_ms();
            if need_ts {
                active.timings.tts_ttfa_ms = Some(now_ms);
            }
            if will_transition {
                self.transition(SessionState::Speaking { turn_id }, now_ms, sink);
            }
        }
        Vec::new()
    }

    fn handle_dac_first_sample<C: Clock>(
        &mut self,
        turn_id: TurnId,
        clock: &C,
    ) -> Vec<SessionAction> {
        if let Some(active) = self.active_turn.as_mut().filter(|a| a.turn_id == turn_id)
            && active.timings.dac_first_sample_ms.is_none()
        {
            active.timings.dac_first_sample_ms = Some(clock.now_ms());
        }
        Vec::new()
    }

    fn handle_playback_drained<C: Clock, S: EventSink>(
        &mut self,
        turn_id: TurnId,
        clock: &C,
        sink: &mut S,
    ) -> Vec<SessionAction> {
        let Some(active) = self.active_turn.as_mut().filter(|a| a.turn_id == turn_id) else {
            return Vec::new();
        };
        active.audio_pending = false;

        match active.progress {
            ResponseProgress::Streaming => Vec::new(),
            ResponseProgress::SegmentClosing => {
                active.progress = ResponseProgress::Streaming;
                let now_ms = clock.now_ms();
                self.transition(SessionState::WaitingOnBackground { turn_id }, now_ms, sink);
                let mut actions = Vec::new();
                self.clear_ducking_action(turn_id, &mut actions);
                actions
            }
            ResponseProgress::TurnCompleting => {
                let now_ms = clock.now_ms();
                let timings = self.complete_active_turn(now_ms, sink);
                let mut actions = Vec::new();
                self.clear_ducking_action(turn_id, &mut actions);
                actions.push(SessionAction::TurnFinished {
                    turn_id,
                    outcome: TurnOutcome::Completed,
                    timings,
                });
                actions
            }
        }
    }

    fn handle_turn_failed<C: Clock, S: EventSink>(
        &mut self,
        turn_id: TurnId,
        clock: &C,
        sink: &mut S,
    ) -> Vec<SessionAction> {
        if self.state.active_turn_id() != Some(turn_id) {
            return Vec::new();
        }
        let now_ms = clock.now_ms();
        let timings = self.finish_turn_to_idle(now_ms, sink);
        let mut actions = Vec::new();
        self.clear_ducking_action(turn_id, &mut actions);
        actions.push(SessionAction::TurnFinished {
            turn_id,
            outcome: TurnOutcome::Failed,
            timings,
        });
        actions
    }

    fn complete_active_turn<S: EventSink>(&mut self, now_ms: u64, sink: &mut S) -> TurnTimings {
        let timings = self
            .active_turn
            .take()
            .map_or_else(TurnTimings::default, |active| {
                if let Some(user_text) = active.pending_user_text {
                    self.history.push_exchange(user_text, active.assistant_text);
                }
                active.timings
            });
        self.last_timings = Some(timings);
        self.clause_splitter.reset();
        self.fold_streak_into_pre_roll();
        self.transition(SessionState::Idle, now_ms, sink);
        timings
    }

    fn finish_turn_to_idle<S: EventSink>(&mut self, now_ms: u64, sink: &mut S) -> TurnTimings {
        let timings = self.take_active_timings();
        self.last_timings = Some(timings);
        self.clause_splitter.reset();
        self.fold_streak_into_pre_roll();
        self.transition(SessionState::Idle, now_ms, sink);
        timings
    }

    fn take_active_timings(&mut self) -> TurnTimings {
        self.active_turn
            .take()
            .map_or_else(TurnTimings::default, |active| active.timings)
    }

    fn record_streak_frame<C: Clock>(&mut self, samples: Vec<f32>, clock: &C) -> u64 {
        let first_ms = if let Some(ts) = self.streak_first_ms {
            ts
        } else {
            let now = clock.now_ms();
            self.streak_first_ms = Some(now);
            now
        };
        self.streak_frames.push_back(samples);
        first_ms
    }

    fn push_pre_roll(&mut self, frame: Vec<f32>) {
        if self.pre_roll.len() == self.config.pre_roll_frames {
            drop(self.pre_roll.pop_front());
        }
        self.pre_roll.push_back(frame);
    }

    fn fold_streak_into_pre_roll(&mut self) {
        self.streak_first_ms = None;
        while let Some(frame) = self.streak_frames.pop_front() {
            self.push_pre_roll(frame);
        }
    }

    fn seed_utterance_from_pre_roll_and_streak(&mut self, start: Vec<f32>) {
        self.utterance_pcm = start;
        while let Some(frame) = self.pre_roll.pop_front() {
            self.utterance_pcm.extend_from_slice(&frame);
        }
        while let Some(frame) = self.streak_frames.pop_front() {
            self.utterance_pcm.extend_from_slice(&frame);
        }
    }

    fn clear_ducking_action(&mut self, turn_id: TurnId, actions: &mut Vec<SessionAction>) {
        if self.playback_ducked {
            self.playback_ducked = false;
            actions.push(SessionAction::SetPlaybackDucking {
                turn_id,
                ducked: false,
            });
        }
    }

    fn transition<S: EventSink>(&mut self, next: SessionState, timestamp_ms: u64, sink: &mut S) {
        let previous = self.state;
        self.state = next;
        sink.on_transition(previous, next, timestamp_ms);
    }
}

impl Default for Session {
    fn default() -> Self {
        Self::with_default_config()
    }
}

fn flush_trailing_clause<C: Clock>(
    splitter: &mut ClauseSplitter,
    active: &mut ActiveTurn,
    turn_id: TurnId,
    clock: &C,
) -> Vec<SessionAction> {
    let Some(clause) = splitter.finish() else {
        return Vec::new();
    };
    active.audio_pending = true;
    if active.timings.first_clause_ms.is_none() {
        active.timings.first_clause_ms = Some(clock.now_ms());
    }
    vec![SessionAction::SpeakClause {
        turn_id,
        text: clause.text,
        starts_sentence: clause.starts_sentence,
    }]
}

const fn is_voiced(speech_prob: f32, threshold: f32) -> bool {
    speech_prob.is_finite() && speech_prob >= threshold
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ClauseSplitterConfig;
    use crate::test_support::{FakeClock, RecordingSink};
    use crate::types::ChatMessage;

    fn test_config() -> SessionConfig {
        SessionConfig {
            sample_rate_hz: 16_000,
            frame_samples: 4,
            pre_roll_frames: 2,
            onset_voiced_frames: 2,
            silence_hysteresis_frames: 3,
            barge_in_duck_frames: 2,
            barge_in_voiced_frames: 2,
            vad_speech_threshold: 0.5,
            barge_in_speech_threshold: 0.7,
            max_history_turns: 2,
            clause: ClauseSplitterConfig {
                min_first_clause_chars: 12,
                max_clause_chars: 80,
            },
        }
    }

    fn vad_frame(tag: f32, prob: f32) -> SessionEvent {
        SessionEvent::VadFrame {
            samples: vec![tag; 4],
            speech_prob: prob,
        }
    }

    fn enter_thinking(
        session: &mut Session,
        clock: &FakeClock,
        sink: &mut RecordingSink,
    ) -> TurnId {
        // 2 pre-roll frames, 2 onset frames, 3 silent hysteresis frames.
        assert!(
            session
                .handle_event(vad_frame(1.0, 0.1), clock, sink)
                .is_empty(),
            "pre-roll 1 emits no actions"
        );
        assert!(
            session
                .handle_event(vad_frame(2.0, 0.1), clock, sink)
                .is_empty(),
            "pre-roll 2 emits no actions"
        );
        assert!(
            session
                .handle_event(vad_frame(3.0, 0.8), clock, sink)
                .is_empty(),
            "onset 1 emits no actions"
        );
        assert!(
            session
                .handle_event(vad_frame(4.0, 0.8), clock, sink)
                .is_empty(),
            "onset 2 enters UserSpeaking"
        );
        assert!(
            session
                .handle_event(vad_frame(5.0, 0.2), clock, sink)
                .is_empty(),
            "silence 1"
        );
        assert!(
            session
                .handle_event(vad_frame(6.0, 0.2), clock, sink)
                .is_empty(),
            "silence 2"
        );
        let actions = session.handle_event(vad_frame(7.0, 0.2), clock, sink);
        assert!(
            matches!(
                actions.as_slice(),
                [SessionAction::TranscribeUtterance {
                    sample_rate_hz: 16_000,
                    ..
                }]
            ),
            "commit emits TranscribeUtterance at 16 kHz"
        );
        session
            .state()
            .active_turn_id()
            .expect("Thinking state has active turn_id")
    }

    #[test]
    fn supplied_text_replaces_active_turns_and_barges_in_without_kept_audio() {
        let clock = FakeClock::scripted(0..100);
        let mut sink = RecordingSink::default();
        for previous_state in [
            SessionState::Thinking {
                turn_id: TurnId::new(1),
            },
            SessionState::Speaking {
                turn_id: TurnId::new(1),
            },
            SessionState::WaitingOnBackground {
                turn_id: TurnId::new(1),
            },
        ] {
            for user_turn in [false, true] {
                let mut session = Session::new(test_config()).expect("valid config");
                let previous = enter_thinking(&mut session, &clock, &mut sink);
                session.state = previous_state;
                session.playback_ducked = matches!(previous_state, SessionState::Speaking { .. });
                let event = if user_turn {
                    SessionEvent::SubmitUserText {
                        text: "A typed question?".to_owned(),
                    }
                } else {
                    SessionEvent::SayText {
                        text: "Read this line.".to_owned(),
                    }
                };
                let actions = session.handle_event(event, &clock, &mut sink);
                let interruption = if matches!(previous_state, SessionState::Speaking { .. }) {
                    assert_eq!(
                        actions[0],
                        SessionAction::SetPlaybackDucking {
                            turn_id: previous,
                            ducked: false,
                        }
                    );
                    &actions[1..]
                } else {
                    &actions
                };
                assert!(matches!(interruption, [
                    SessionAction::CancelTurn { turn_id },
                    SessionAction::FlushPlayback { .. },
                    SessionAction::TurnFinished { outcome: TurnOutcome::Interrupted, .. },
                    _,
                ] if *turn_id == previous));
                assert!(matches!(session.state(), SessionState::Thinking { turn_id }
                    if turn_id == TurnId::new(2)));
                assert_eq!(
                    session.handle_event(vad_frame(8.0, 0.9), &clock, &mut sink),
                    []
                );
                let barge_actions = session.handle_event(vad_frame(9.0, 0.9), &clock, &mut sink);
                assert!(matches!(
                    barge_actions.as_slice(),
                    [
                        SessionAction::CancelTurn { .. },
                        SessionAction::FlushPlayback { .. },
                        SessionAction::TurnFinished {
                            outcome: TurnOutcome::Interrupted,
                            ..
                        },
                    ]
                ));
                assert_eq!(session.state(), SessionState::UserSpeaking);
                assert_eq!(&session.utterance_pcm[..4], &[8.0; 4]);
                for refused in [
                    SessionEvent::SayText {
                        text: "Replay.".to_owned(),
                    },
                    SessionEvent::SubmitUserText {
                        text: "Ask.".to_owned(),
                    },
                ] {
                    assert_eq!(session.handle_event(refused, &clock, &mut sink), []);
                    assert_eq!(session.state(), SessionState::UserSpeaking);
                }
            }
        }
    }

    #[test]
    fn supplied_text_completion_preserves_only_the_user_exchange() {
        let clock = FakeClock::scripted(0..100);
        let mut sink = RecordingSink::default();
        let mut session = Session::new(test_config()).expect("valid config");
        let actions = session.handle_event(
            SessionEvent::SayText {
                text: "Read this line.".to_owned(),
            },
            &clock,
            &mut sink,
        );
        let turn_id = TurnId::new(1);
        assert_eq!(
            actions,
            [SessionAction::SpeakClause {
                turn_id,
                text: "Read this line.".to_owned(),
                starts_sentence: true,
            }]
        );
        assert!(
            session
                .active_turn
                .as_ref()
                .expect("active turn")
                .pending_user_text
                .is_none()
        );
        let completion =
            session.handle_event(SessionEvent::PlaybackDrained { turn_id }, &clock, &mut sink);
        assert!(matches!(
            completion.as_slice(),
            [SessionAction::TurnFinished {
                outcome: TurnOutcome::Completed,
                ..
            }]
        ));
        assert_eq!(session.state(), SessionState::Idle);
        assert_eq!(session.history().messages(), []);

        let response = session.handle_event(
            SessionEvent::SubmitUserText {
                text: "A question?".to_owned(),
            },
            &clock,
            &mut sink,
        );
        let typed_turn = TurnId::new(2);
        assert_eq!(
            response,
            [SessionAction::StartResponse {
                turn_id: typed_turn,
                messages: vec![ChatMessage::user("A question?")],
            }]
        );
        for event in [
            SessionEvent::Responder {
                turn_id: typed_turn,
                event: ResponderEvent::TextDelta("An answer.".to_owned()),
            },
            SessionEvent::Responder {
                turn_id: typed_turn,
                event: ResponderEvent::TurnComplete,
            },
            SessionEvent::PlaybackDrained {
                turn_id: typed_turn,
            },
        ] {
            drop(session.handle_event(event, &clock, &mut sink));
        }
        assert_eq!(session.state(), SessionState::Idle);
        assert_eq!(
            session.history().messages(),
            &[
                ChatMessage::user("A question?"),
                ChatMessage::assistant("An answer.")
            ]
        );
    }

    #[test]
    fn supplied_text_refuses_blank_text_and_exhausted_turn_ids_without_interrupting() {
        let clock = FakeClock::scripted(0..100);
        let mut sink = RecordingSink::default();
        let mut session = Session::new(test_config()).expect("valid config");
        let turn_id = enter_thinking(&mut session, &clock, &mut sink);
        assert_eq!(
            session.handle_event(
                SessionEvent::SayText {
                    text: " \t".to_owned()
                },
                &clock,
                &mut sink
            ),
            []
        );
        session.last_turn_id = TurnId::new(u64::MAX);
        assert_eq!(
            session.handle_event(
                SessionEvent::SubmitUserText {
                    text: "Question?".to_owned()
                },
                &clock,
                &mut sink
            ),
            []
        );
        assert_eq!(session.state(), SessionState::Thinking { turn_id });
    }

    #[test]
    fn constructors_and_getters_validate_config() {
        let mut bad = test_config();
        bad.frame_samples = 0;
        assert_eq!(
            Session::new(bad).expect_err("invalid config must fail"),
            ConfigError::ZeroCount {
                field: "frame_samples"
            },
            "new propagates ConfigError"
        );

        let default_session = Session::default();
        assert_eq!(
            default_session.state(),
            SessionState::Idle,
            "default starts Idle"
        );
        assert_eq!(
            default_session.config().frame_samples,
            512,
            "default frame_samples is 512"
        );
        assert!(
            default_session.history().is_empty(),
            "default history starts empty"
        );
        assert_eq!(
            default_session.last_timings(),
            None,
            "fresh session has no last_timings"
        );
    }

    #[test]
    fn wrong_length_frames_and_pre_roll_onset_seed_utterance() {
        let mut session = Session::new(test_config()).expect("valid test config");
        let clock = FakeClock::scripted([10, 30, 62, 190]);
        let mut sink = RecordingSink::default();

        for len in [3, 5] {
            let ignored = session.handle_event(
                SessionEvent::VadFrame {
                    samples: vec![9.0; len],
                    speech_prob: 0.99,
                },
                &clock,
                &mut sink,
            );
            assert!(ignored.is_empty(), "invalid length {len} must be ignored");
        }
        assert_eq!(session.state(), SessionState::Idle, "state remains Idle");

        // Fill pre-roll beyond capacity (frame 1.0 evicted), then break an onset streak.
        drop(session.handle_event(vad_frame(1.0, 0.1), &clock, &mut sink));
        drop(session.handle_event(vad_frame(2.0, 0.49), &clock, &mut sink));
        drop(session.handle_event(vad_frame(3.0, f32::NAN), &clock, &mut sink));
        drop(session.handle_event(vad_frame(4.0, 0.5), &clock, &mut sink)); // ts=10
        assert_eq!(session.state(), SessionState::Idle, "N-1 stays Idle");
        drop(session.handle_event(vad_frame(5.0, f32::INFINITY), &clock, &mut sink));

        // Confirm onset with [6.0, 7.0] -> pre-roll is [4.0, 5.0].
        drop(session.handle_event(vad_frame(6.0, 0.5), &clock, &mut sink)); // ts=30
        drop(session.handle_event(vad_frame(7.0, 0.6), &clock, &mut sink)); // ts=62
        assert_eq!(
            session.state(),
            SessionState::UserSpeaking,
            "confirmed onset enters UserSpeaking"
        );

        // Wrong-length frame while UserSpeaking is ignored without affecting silence hysteresis.
        drop(session.handle_event(
            SessionEvent::VadFrame {
                samples: vec![9.0; 2],
                speech_prob: 0.0,
            },
            &clock,
            &mut sink,
        ));

        // K - 1 silent frames, speech resumption resets counter, then K silent frames commit.
        drop(session.handle_event(vad_frame(8.0, 0.49), &clock, &mut sink));
        drop(session.handle_event(vad_frame(9.0, f32::NEG_INFINITY), &clock, &mut sink));
        assert_eq!(
            session.state(),
            SessionState::UserSpeaking,
            "K-1 stays UserSpeaking"
        );
        drop(session.handle_event(vad_frame(10.0, 0.5), &clock, &mut sink));
        drop(session.handle_event(vad_frame(11.0, 0.1), &clock, &mut sink));
        drop(session.handle_event(vad_frame(12.0, 0.1), &clock, &mut sink));
        let actions = session.handle_event(vad_frame(13.0, 0.1), &clock, &mut sink);
        let turn1 = TurnId::new(1);
        let expected_pcm: Vec<f32> = [4.0_f32, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0, 12.0, 13.0]
            .into_iter()
            .flat_map(|tag| [tag; 4])
            .collect();
        assert_eq!(
            actions,
            vec![SessionAction::TranscribeUtterance {
                turn_id: turn1,
                pcm: expected_pcm,
                sample_rate_hz: 16_000,
            }],
            "seeded utterance has pre-roll + onset without duplication + speech"
        );
        assert_eq!(
            sink.records,
            vec![
                (SessionState::Idle, SessionState::UserSpeaking, 62),
                (
                    SessionState::UserSpeaking,
                    SessionState::Thinking { turn_id: turn1 },
                    190
                ),
            ],
            "exact onset and commit transition timestamps recorded"
        );
        clock.assert_exhausted();
    }

    #[test]
    fn default_lead_in_keeps_the_19_frames_before_speech() {
        let mut session = Session::default();
        let clock = FakeClock::scripted([10, 30, 62]);
        let mut sink = RecordingSink::default();
        let frame = |tag: u16, speech_prob: f32| SessionEvent::VadFrame {
            samples: vec![f32::from(tag); 512],
            speech_prob,
        };

        // 25 unvoiced, 2 voiced, then 9 silent frames to end the turn.
        for tag in 1..=25 {
            drop(session.handle_event(frame(tag, 0.1), &clock, &mut sink));
        }
        for tag in 26..=27 {
            drop(session.handle_event(frame(tag, 0.9), &clock, &mut sink));
        }
        let mut actions = Vec::new();
        for tag in 28..=36 {
            actions = session.handle_event(frame(tag, 0.1), &clock, &mut sink);
        }

        let expected_pcm: Vec<f32> = (7_u16..=36)
            .flat_map(|tag| vec![f32::from(tag); 512])
            .collect();
        assert_eq!(
            actions,
            vec![SessionAction::TranscribeUtterance {
                turn_id: TurnId::new(1),
                pcm: expected_pcm,
                sample_rate_hz: 16_000,
            }],
            "the utterance starts with the 19 unvoiced frames before the first voiced one"
        );
    }

    #[test]
    fn single_frame_onset_and_barge_in_plus_turn_id_overflow_fail_closed() {
        let mut cfg = test_config();
        cfg.onset_voiced_frames = 1;
        cfg.barge_in_duck_frames = 1;
        cfg.barge_in_voiced_frames = 1;
        cfg.silence_hysteresis_frames = 1;

        let mut session = Session::new(cfg).expect("valid config");
        let clock = FakeClock::scripted([100, 200, 300, 400]);
        let mut sink = RecordingSink::default();

        drop(session.handle_event(vad_frame(1.0, 0.9), &clock, &mut sink));
        assert_eq!(
            session.state(),
            SessionState::UserSpeaking,
            "1-frame onset transitions immediately"
        );
        let commit = session.handle_event(vad_frame(2.0, 0.0), &clock, &mut sink);
        assert_eq!(commit.len(), 1, "commit emits TranscribeUtterance");
        let barge = session.handle_event(vad_frame(3.0, 0.9), &clock, &mut sink);
        assert_eq!(barge.len(), 3, "barge-in emits Cancel, Flush, TurnFinished");
        assert_eq!(
            session.last_timings().and_then(|t| t.barge_in_cutoff_ms),
            Some(0),
            "single-frame barge-in has 0 ms cutoff"
        );

        session.last_turn_id = TurnId::new(u64::MAX);
        let overflow_actions = session.handle_event(vad_frame(4.0, 0.0), &clock, &mut sink);
        assert!(
            overflow_actions.is_empty(),
            "TurnId overflow must not emit TranscribeUtterance"
        );
        assert_eq!(
            session.state(),
            SessionState::Idle,
            "TurnId overflow fails closed to Idle"
        );
        assert_eq!(
            session.last_turn_id,
            TurnId::new(u64::MAX),
            "TurnId must not wrap or change on overflow"
        );
        clock.assert_exhausted();
    }

    fn send(
        session: &mut Session,
        ev: SessionEvent,
        clock: &FakeClock,
        sink: &mut RecordingSink,
    ) -> Vec<SessionAction> {
        session.handle_event(ev, clock, sink)
    }

    #[test]
    fn full_turn_complete_first_timings_and_history() {
        let mut session = Session::new(test_config()).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 180, 260, 350, 400, 600]);
        let mut sink = RecordingSink::default();

        let turn_id = enter_thinking(&mut session, &clock, &mut sink);
        let ready = SessionEvent::TranscriptReady {
            turn_id,
            text: "Hello there".to_owned(),
        };
        assert_eq!(
            send(&mut session, ready, &clock, &mut sink),
            vec![SessionAction::StartResponse {
                turn_id,
                messages: vec![ChatMessage::user("Hello there")],
            }],
            "TranscriptReady emits StartResponse"
        );
        let delta = SessionEvent::Responder {
            turn_id,
            event: ResponderEvent::TextDelta("Hi! ".to_owned()),
        };
        assert_eq!(
            send(&mut session, delta, &clock, &mut sink),
            vec![SessionAction::SpeakClause {
                turn_id,
                text: "Hi!".to_owned(),
                starts_sentence: true,
            }],
            "sentence emits SpeakClause"
        );
        drop(send(
            &mut session,
            SessionEvent::TtsFirstAudio { turn_id },
            &clock,
            &mut sink,
        ));
        drop(send(
            &mut session,
            SessionEvent::TtsFirstAudio { turn_id },
            &clock,
            &mut sink,
        ));
        drop(send(
            &mut session,
            SessionEvent::DacFirstSample { turn_id },
            &clock,
            &mut sink,
        ));
        drop(send(
            &mut session,
            SessionEvent::DacFirstSample { turn_id },
            &clock,
            &mut sink,
        ));
        let complete = SessionEvent::Responder {
            turn_id,
            event: ResponderEvent::TurnComplete,
        };
        assert!(
            send(&mut session, complete, &clock, &mut sink).is_empty(),
            "complete-first waits for PlaybackDrained"
        );

        let expected_timings = TurnTimings {
            speech_start_ms: Some(10),
            vad_end_ms: Some(100),
            stt_done_ms: Some(180),
            llm_ttft_ms: Some(260),
            first_clause_ms: Some(260),
            tts_ttfa_ms: Some(350),
            dac_first_sample_ms: Some(400),
            barge_in_cutoff_ms: None,
        };
        let drained = SessionEvent::PlaybackDrained { turn_id };
        assert_eq!(
            send(&mut session, drained, &clock, &mut sink),
            vec![SessionAction::TurnFinished {
                turn_id,
                outcome: TurnOutcome::Completed,
                timings: expected_timings,
            }],
            "PlaybackDrained emits TurnFinished(Completed)"
        );
        assert_eq!(
            session.last_timings(),
            Some(expected_timings),
            "last_timings saved"
        );
        assert_eq!(
            session.history().messages(),
            &[
                ChatMessage::user("Hello there"),
                ChatMessage::assistant("Hi! "),
            ],
            "completed turn committed to history"
        );
        clock.assert_exhausted();
    }

    #[test]
    fn duplicate_transcript_and_tool_call_keep_state() {
        let mut session = Session::new(test_config()).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 150]);
        let mut sink = RecordingSink::default();

        let turn_id = enter_thinking(&mut session, &clock, &mut sink);
        drop(send(
            &mut session,
            SessionEvent::TranscriptReady {
                turn_id,
                text: "What time is it?".to_owned(),
            },
            &clock,
            &mut sink,
        ));
        assert!(
            send(
                &mut session,
                SessionEvent::TranscriptReady {
                    turn_id,
                    text: "Dup".to_owned(),
                },
                &clock,
                &mut sink,
            )
            .is_empty(),
            "duplicate TranscriptReady ignored"
        );
        let tool_ev = SessionEvent::Responder {
            turn_id,
            event: ResponderEvent::ToolCall {
                id: "call_1".to_owned(),
                name: "clock".to_owned(),
                arguments_json: "{}".to_owned(),
            },
        };
        assert_eq!(
            send(&mut session, tool_ev, &clock, &mut sink),
            vec![SessionAction::InvokeTool {
                turn_id,
                id: "call_1".to_owned(),
                name: "clock".to_owned(),
                arguments_json: "{}".to_owned(),
            }],
            "ToolCall emits InvokeTool"
        );
        assert_eq!(
            session.state(),
            SessionState::Thinking { turn_id },
            "ToolCall leaves state unchanged"
        );
        clock.assert_exhausted();
    }

    #[test]
    fn segment_done_and_follow_up_segment_transitions() {
        let mut session = Session::new(test_config()).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 150, 200, 220, 250, 280, 320, 500]);
        let mut sink = RecordingSink::default();

        let turn_id = enter_thinking(&mut session, &clock, &mut sink);
        drop(send(
            &mut session,
            SessionEvent::TranscriptReady {
                turn_id,
                text: "Check status".to_owned(),
            },
            &clock,
            &mut sink,
        ));
        let buf = SessionEvent::Responder {
            turn_id,
            event: ResponderEvent::TextDelta("Checking".to_owned()),
        };
        assert!(
            send(&mut session, buf, &clock, &mut sink).is_empty(),
            "short delta buffered"
        );
        let seg_done = SessionEvent::Responder {
            turn_id,
            event: ResponderEvent::SegmentDone,
        };
        assert_eq!(
            send(&mut session, seg_done.clone(), &clock, &mut sink),
            vec![SessionAction::SpeakClause {
                turn_id,
                text: "Checking".to_owned(),
                starts_sentence: true,
            }],
            "SegmentDone flushes trailing clause"
        );
        drop(send(
            &mut session,
            SessionEvent::TtsFirstAudio { turn_id },
            &clock,
            &mut sink,
        ));
        drop(send(
            &mut session,
            SessionEvent::DacFirstSample { turn_id },
            &clock,
            &mut sink,
        ));
        let drained = SessionEvent::PlaybackDrained { turn_id };
        assert!(
            send(&mut session, drained.clone(), &clock, &mut sink).is_empty(),
            "PlaybackDrained in SegmentClosing emits no actions"
        );
        assert_eq!(
            session.state(),
            SessionState::WaitingOnBackground { turn_id },
            "entered WaitingOnBackground"
        );
        assert!(
            send(&mut session, seg_done, &clock, &mut sink).is_empty(),
            "duplicate SegmentDone in WaitingOnBackground is a no-op"
        );
        let seg2 = SessionEvent::Responder {
            turn_id,
            event: ResponderEvent::TextDelta("All green.".to_owned()),
        };
        assert_eq!(
            send(&mut session, seg2, &clock, &mut sink),
            vec![SessionAction::SpeakClause {
                turn_id,
                text: "All green.".to_owned(),
                starts_sentence: true,
            }],
            "follow-up TextDelta emits SpeakClause"
        );
        drop(send(
            &mut session,
            SessionEvent::TtsFirstAudio { turn_id },
            &clock,
            &mut sink,
        ));
        assert_eq!(
            session.state(),
            SessionState::Speaking { turn_id },
            "TtsFirstAudio moves WaitingOnBackground -> Speaking"
        );
        assert!(
            send(&mut session, drained, &clock, &mut sink).is_empty(),
            "drained-first waits for TurnComplete"
        );
        clock.assert_exhausted();
    }

    #[test]
    fn follow_up_segment_after_waiting_on_background_stays_speaking_on_drain() {
        let mut session = Session::new(test_config()).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 150, 200, 220, 250, 320, 500]);
        let mut sink = RecordingSink::default();

        let turn_id = enter_thinking(&mut session, &clock, &mut sink);
        let text_delta = |text: &str| SessionEvent::Responder {
            turn_id,
            event: ResponderEvent::TextDelta(text.to_owned()),
        };
        let speak = |text: &str| {
            vec![SessionAction::SpeakClause {
                turn_id,
                text: text.to_owned(),
                starts_sentence: true,
            }]
        };
        let transcript = SessionEvent::TranscriptReady {
            turn_id,
            text: "Check status".to_owned(),
        };
        let seg_done = SessionEvent::Responder {
            turn_id,
            event: ResponderEvent::SegmentDone,
        };
        let tts = SessionEvent::TtsFirstAudio { turn_id };
        let drained = SessionEvent::PlaybackDrained { turn_id };

        drop(send(&mut session, transcript, &clock, &mut sink));
        assert!(
            send(&mut session, text_delta("Checking"), &clock, &mut sink).is_empty(),
            "short delta buffered"
        );
        assert_eq!(
            send(&mut session, seg_done, &clock, &mut sink),
            speak("Checking"),
            "SegmentDone flushes trailing clause"
        );
        drop(send(&mut session, tts.clone(), &clock, &mut sink));
        assert!(
            send(&mut session, drained.clone(), &clock, &mut sink).is_empty(),
            "PlaybackDrained in SegmentClosing emits no actions"
        );

        let thinking = SessionState::Thinking { turn_id };
        let speaking = SessionState::Speaking { turn_id };
        let waiting = SessionState::WaitingOnBackground { turn_id };
        assert_eq!(session.state(), waiting, "entered WaitingOnBackground");

        assert_eq!(
            send(&mut session, text_delta("All green."), &clock, &mut sink),
            speak("All green."),
            "follow-up TextDelta emits SpeakClause without a second SegmentDone"
        );
        drop(send(&mut session, tts, &clock, &mut sink));
        assert!(
            send(&mut session, drained, &clock, &mut sink).is_empty(),
            "follow-up PlaybackDrained without SegmentDone emits no actions"
        );
        assert_eq!(
            session.state(),
            speaking,
            "follow-up PlaybackDrained without SegmentDone keeps state in Speaking"
        );
        assert_eq!(
            sink.records,
            vec![
                (SessionState::Idle, SessionState::UserSpeaking, 42),
                (SessionState::UserSpeaking, thinking, 100),
                (thinking, speaking, 250),
                (speaking, waiting, 320),
                (waiting, speaking, 500),
            ],
            "no extra EventSink transitions after follow-up PlaybackDrained"
        );
        clock.assert_exhausted();
    }

    #[test]
    fn drained_first_with_trailing_text_at_turn_complete() {
        let mut session = Session::new(test_config()).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 150, 200, 220, 300]);
        let mut sink = RecordingSink::default();

        let turn_id = enter_thinking(&mut session, &clock, &mut sink);
        drop(send(
            &mut session,
            SessionEvent::TranscriptReady {
                turn_id,
                text: "Ping".to_owned(),
            },
            &clock,
            &mut sink,
        ));
        drop(send(
            &mut session,
            SessionEvent::Responder {
                turn_id,
                event: ResponderEvent::TextDelta("Pong.".to_owned()),
            },
            &clock,
            &mut sink,
        ));
        drop(send(
            &mut session,
            SessionEvent::TtsFirstAudio { turn_id },
            &clock,
            &mut sink,
        ));
        assert!(
            send(
                &mut session,
                SessionEvent::PlaybackDrained { turn_id },
                &clock,
                &mut sink
            )
            .is_empty(),
            "first PlaybackDrained while Streaming waits for TurnComplete"
        );
        drop(send(
            &mut session,
            SessionEvent::Responder {
                turn_id,
                event: ResponderEvent::TextDelta(" Done".to_owned()),
            },
            &clock,
            &mut sink,
        ));
        assert_eq!(
            send(
                &mut session,
                SessionEvent::Responder {
                    turn_id,
                    event: ResponderEvent::TurnComplete,
                },
                &clock,
                &mut sink,
            ),
            vec![SessionAction::SpeakClause {
                turn_id,
                text: "Done".to_owned(),
                starts_sentence: true,
            }],
            "TurnComplete flushes buffered trailing clause and awaits second drain"
        );
        let finished = send(
            &mut session,
            SessionEvent::PlaybackDrained { turn_id },
            &clock,
            &mut sink,
        );
        assert!(
            matches!(
                finished.as_slice(),
                [SessionAction::TurnFinished {
                    outcome: TurnOutcome::Completed,
                    ..
                }]
            ),
            "second PlaybackDrained completes turn"
        );
        clock.assert_exhausted();
    }

    #[test]
    fn segment_done_and_turn_complete_without_pending_audio() {
        let mut session = Session::new(test_config()).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 120, 200]);
        let mut sink = RecordingSink::default();

        let turn1 = enter_thinking(&mut session, &clock, &mut sink);
        assert!(
            session
                .handle_event(
                    SessionEvent::Responder {
                        turn_id: turn1,
                        event: ResponderEvent::SegmentDone,
                    },
                    &clock,
                    &mut sink,
                )
                .is_empty(),
            "silent SegmentDone transitions Thinking -> WaitingOnBackground"
        );
        assert_eq!(
            session.state(),
            SessionState::WaitingOnBackground { turn_id: turn1 },
            "entered WaitingOnBackground"
        );
        let done = session.handle_event(
            SessionEvent::Responder {
                turn_id: turn1,
                event: ResponderEvent::TurnComplete,
            },
            &clock,
            &mut sink,
        );
        assert!(
            matches!(
                done.as_slice(),
                [SessionAction::TurnFinished {
                    outcome: TurnOutcome::Completed,
                    ..
                }]
            ),
            "direct TurnComplete from WaitingOnBackground completes turn"
        );
        assert!(
            session.history().is_empty(),
            "turn without TranscriptReady must never store orphaned assistant message"
        );
        clock.assert_exhausted();
    }

    fn pcm_of(tags: &[f32]) -> Vec<f32> {
        tags.iter().flat_map(|&tag| [tag; 4]).collect()
    }

    /// Speaks two voiced frames and asserts they interrupt `turn_id`.
    fn carry_on(
        session: &mut Session,
        tags: [f32; 2],
        turn_id: TurnId,
        clock: &FakeClock,
        sink: &mut RecordingSink,
    ) {
        drop(send(session, vad_frame(tags[0], 0.9), clock, sink));
        let actions = send(session, vad_frame(tags[1], 0.9), clock, sink);
        assert_eq!(
            actions.first(),
            Some(&SessionAction::CancelTurn { turn_id }),
            "speech interrupts the turn"
        );
    }

    /// Commits the utterance in progress with three silent frames and asserts its audio.
    fn commit(
        session: &mut Session,
        tags: [f32; 3],
        expected: &[f32],
        clock: &FakeClock,
        sink: &mut RecordingSink,
    ) -> TurnId {
        drop(send(session, vad_frame(tags[0], 0.1), clock, sink));
        drop(send(session, vad_frame(tags[1], 0.1), clock, sink));
        let actions = send(session, vad_frame(tags[2], 0.1), clock, sink);
        let turn_id = session
            .state()
            .active_turn_id()
            .expect("commit starts a turn");
        assert_eq!(
            actions,
            vec![SessionAction::TranscribeUtterance {
                turn_id,
                pcm: pcm_of(expected),
                sample_rate_hz: 16_000,
            }],
            "the utterance holds each expected frame once, in order"
        );
        turn_id
    }

    /// Commits frames 50..=52 after `lead`, ends that turn and returns its speech start.
    fn commit_and_fail(
        session: &mut Session,
        lead: [f32; 2],
        clock: &FakeClock,
        sink: &mut RecordingSink,
    ) -> Option<u64> {
        let expected = [lead[0], lead[1], 50.0, 51.0, 52.0];
        let turn_id = commit(session, [50.0, 51.0, 52.0], &expected, clock, sink);
        let failed = SessionEvent::TurnFailed {
            turn_id,
            reason: "done".to_owned(),
        };
        drop(send(session, failed, clock, sink));
        session.last_timings().and_then(|t| t.speech_start_ms)
    }

    #[test]
    fn barge_in_after_reply_text_but_before_audio_keeps_the_whole_sentence() {
        let mut session = Session::new(test_config()).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 110, 120, 140, 150, 190]);
        let mut sink = RecordingSink::default();

        let t1 = enter_thinking(&mut session, &clock, &mut sink);
        let ready = SessionEvent::TranscriptReady {
            turn_id: t1,
            text: "Question".to_owned(),
        };
        drop(send(&mut session, ready, &clock, &mut sink));
        let delta = SessionEvent::Responder {
            turn_id: t1,
            event: ResponderEvent::TextDelta("Hello. ".to_owned()),
        };
        assert_eq!(
            send(&mut session, delta, &clock, &mut sink),
            vec![SessionAction::SpeakClause {
                turn_id: t1,
                text: "Hello.".to_owned(),
                starts_sentence: true,
            }],
            "a clause waits to play"
        );
        carry_on(&mut session, [20.0, 21.0], t1, &clock, &mut sink);
        let joined = [
            1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 20.0, 21.0, 22.0, 23.0, 24.0,
        ];
        _ = commit(&mut session, [22.0, 23.0, 24.0], &joined, &clock, &mut sink);
        clock.assert_exhausted();
    }

    #[test]
    fn two_pauses_join_into_one_utterance_timed_from_the_first_piece() {
        let mut session = Session::new(test_config()).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 120, 140, 190, 210, 230, 290, 300]);
        let mut sink = RecordingSink::default();

        let t1 = enter_thinking(&mut session, &clock, &mut sink);
        carry_on(&mut session, [20.0, 21.0], t1, &clock, &mut sink);
        let second = [
            1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 20.0, 21.0, 22.0, 23.0, 24.0,
        ];
        let t2 = commit(&mut session, [22.0, 23.0, 24.0], &second, &clock, &mut sink);
        carry_on(&mut session, [30.0, 31.0], t2, &clock, &mut sink);
        let third = [
            1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 20.0, 21.0, 22.0, 23.0, 24.0, 30.0, 31.0, 32.0,
            33.0, 34.0,
        ];
        let t3 = commit(&mut session, [32.0, 33.0, 34.0], &third, &clock, &mut sink);
        let failed = SessionEvent::TurnFailed {
            turn_id: t3,
            reason: "done".to_owned(),
        };
        assert_eq!(
            send(&mut session, failed, &clock, &mut sink),
            vec![SessionAction::TurnFinished {
                turn_id: t3,
                outcome: TurnOutcome::Failed,
                timings: TurnTimings {
                    speech_start_ms: Some(10),
                    vad_end_ms: Some(290),
                    ..TurnTimings::default()
                },
            }],
            "the joined turn starts where the first piece did"
        );
        clock.assert_exhausted();
    }

    #[test]
    fn reply_audio_arriving_mid_streak_drops_the_kept_audio() {
        let mut session = Session::new(test_config()).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 140, 160, 172, 250, 300]);
        let mut sink = RecordingSink::default();

        let t1 = enter_thinking(&mut session, &clock, &mut sink);
        drop(send(&mut session, vad_frame(20.0, 0.9), &clock, &mut sink));
        let audio = SessionEvent::TtsFirstAudio { turn_id: t1 };
        drop(send(&mut session, audio, &clock, &mut sink));
        drop(send(&mut session, vad_frame(21.0, 0.9), &clock, &mut sink));
        let speech_start_ms = commit_and_fail(&mut session, [20.0, 21.0], &clock, &mut sink);
        assert_eq!(speech_start_ms, Some(140), "starts at the new voiced frame");
        clock.assert_exhausted();
    }

    #[test]
    fn segment_done_while_thinking_drops_the_kept_audio() {
        let mut session = Session::new(test_config()).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 110, 120, 140, 160, 250, 300]);
        let mut sink = RecordingSink::default();

        let t1 = enter_thinking(&mut session, &clock, &mut sink);
        for event in [
            ResponderEvent::TextDelta("Checking".to_owned()),
            ResponderEvent::SegmentDone,
        ] {
            let responder = SessionEvent::Responder { turn_id: t1, event };
            drop(send(&mut session, responder, &clock, &mut sink));
        }
        assert_eq!(
            session.state(),
            SessionState::Thinking { turn_id: t1 },
            "the flushed clause is still waiting to play"
        );
        carry_on(&mut session, [20.0, 21.0], t1, &clock, &mut sink);
        let speech_start_ms = commit_and_fail(&mut session, [20.0, 21.0], &clock, &mut sink);
        assert_eq!(speech_start_ms, Some(140), "starts at the new voiced frame");
        clock.assert_exhausted();
    }

    #[test]
    fn a_turn_that_called_a_tool_is_not_joined() {
        let mut session = Session::new(test_config()).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 120, 140, 250, 300]);
        let mut sink = RecordingSink::default();

        let t1 = enter_thinking(&mut session, &clock, &mut sink);
        let call = SessionEvent::Responder {
            turn_id: t1,
            event: ResponderEvent::ToolCall {
                id: "call_1".to_owned(),
                name: "lights".to_owned(),
                arguments_json: "{}".to_owned(),
            },
        };
        assert_eq!(
            send(&mut session, call, &clock, &mut sink),
            vec![SessionAction::InvokeTool {
                turn_id: t1,
                id: "call_1".to_owned(),
                name: "lights".to_owned(),
                arguments_json: "{}".to_owned(),
            }],
            "ToolCall still emits InvokeTool"
        );
        carry_on(&mut session, [20.0, 21.0], t1, &clock, &mut sink);
        _ = commit_and_fail(&mut session, [20.0, 21.0], &clock, &mut sink);
        clock.assert_exhausted();
    }

    #[test]
    fn stale_reply_events_do_not_stop_the_join() {
        let mut session = Session::new(test_config()).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 120, 140, 190]);
        let mut sink = RecordingSink::default();

        let t1 = enter_thinking(&mut session, &clock, &mut sink);
        let stale = TurnId::new(99);
        let call = ResponderEvent::ToolCall {
            id: "1".to_owned(),
            name: "n".to_owned(),
            arguments_json: "{}".to_owned(),
        };
        for event in [
            SessionEvent::TtsFirstAudio { turn_id: stale },
            SessionEvent::Responder {
                turn_id: stale,
                event: ResponderEvent::SegmentDone,
            },
            SessionEvent::Responder {
                turn_id: stale,
                event: call,
            },
        ] {
            assert!(
                send(&mut session, event, &clock, &mut sink).is_empty(),
                "stale events are dropped"
            );
        }
        carry_on(&mut session, [20.0, 21.0], t1, &clock, &mut sink);
        let joined = [
            1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 20.0, 21.0, 22.0, 23.0, 24.0,
        ];
        _ = commit(&mut session, [22.0, 23.0, 24.0], &joined, &clock, &mut sink);
        clock.assert_exhausted();
    }

    #[test]
    fn asymmetric_barge_in_from_thinking_seeds_pre_roll_and_onset() {
        let mut session = Session::new(test_config()).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 120, 140, 172, 200]);
        let mut sink = RecordingSink::default();

        let t1 = enter_thinking(&mut session, &clock, &mut sink);
        // Sub-barge-in prob (0.69 >= vad 0.5, < barge_in 0.7) is ignored as non-barge-in.
        drop(session.handle_event(vad_frame(20.0, 0.69), &clock, &mut sink));
        // Broken barge-in streak (1 frame at 0.7, then NaN folds back into pre-roll).
        drop(session.handle_event(vad_frame(21.0, 0.7), &clock, &mut sink));
        drop(session.handle_event(vad_frame(22.0, f32::NAN), &clock, &mut sink));
        // Confirmed 2-frame barge-in at ts=140, 172 -> cutoff = 32 ms.
        drop(session.handle_event(vad_frame(23.0, 0.7), &clock, &mut sink));
        let barge = session.handle_event(vad_frame(24.0, 0.85), &clock, &mut sink);
        assert_eq!(
            barge,
            vec![
                SessionAction::CancelTurn { turn_id: t1 },
                SessionAction::FlushPlayback { turn_id: t1 },
                SessionAction::TurnFinished {
                    turn_id: t1,
                    outcome: TurnOutcome::Interrupted,
                    timings: TurnTimings {
                        speech_start_ms: Some(10),
                        vad_end_ms: Some(100),
                        barge_in_cutoff_ms: Some(32),
                        ..TurnTimings::default()
                    },
                },
            ],
            "barge-in in Thinking emits CancelTurn, FlushPlayback, TurnFinished(Interrupted)"
        );
        assert_eq!(
            session.last_timings().and_then(|t| t.barge_in_cutoff_ms),
            Some(32),
            "barge_in_cutoff_ms saved"
        );

        for tag in [25.0_f32, 26.0] {
            drop(session.handle_event(vad_frame(tag, 0.1), &clock, &mut sink));
        }
        let commit2 = session.handle_event(vad_frame(27.0, 0.1), &clock, &mut sink);
        // Turn 1's whole audio (1..=7), then the pre-roll, new speech and trailing silence.
        let expected_pcm = pcm_of(&[
            1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 21.0, 22.0, 23.0, 24.0, 25.0, 26.0, 27.0,
        ]);
        assert_eq!(
            commit2,
            vec![SessionAction::TranscribeUtterance {
                turn_id: TurnId::new(2),
                pcm: expected_pcm,
                sample_rate_hz: 16_000,
            }],
            "turn 2 seeded with turn 1 + barge-in pre-roll + onset without duplication"
        );
        clock.assert_exhausted();
    }

    #[test]
    fn asymmetric_barge_in_from_speaking() {
        let mut session = Session::new(test_config()).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 110, 120, 130, 150, 190, 250, 300]);
        let mut sink = RecordingSink::default();

        let t1 = enter_thinking(&mut session, &clock, &mut sink);
        drop(send(
            &mut session,
            SessionEvent::TranscriptReady {
                turn_id: t1,
                text: "Question".to_owned(),
            },
            &clock,
            &mut sink,
        ));
        drop(send(
            &mut session,
            SessionEvent::Responder {
                turn_id: t1,
                event: ResponderEvent::TextDelta("Hello. Unfinished".to_owned()),
            },
            &clock,
            &mut sink,
        ));
        drop(send(
            &mut session,
            SessionEvent::TtsFirstAudio { turn_id: t1 },
            &clock,
            &mut sink,
        ));
        assert_eq!(
            session.state(),
            SessionState::Speaking { turn_id: t1 },
            "entered Speaking(1)"
        );
        drop(send(&mut session, vad_frame(30.0, 0.8), &clock, &mut sink));
        let b1 = send(&mut session, vad_frame(31.0, 0.8), &clock, &mut sink);
        assert!(
            matches!(
                b1.as_slice(),
                [
                    SessionAction::CancelTurn { turn_id },
                    SessionAction::FlushPlayback { .. },
                    SessionAction::TurnFinished {
                        outcome: TurnOutcome::Interrupted,
                        timings: TurnTimings {
                            barge_in_cutoff_ms: Some(40),
                            ..
                        },
                        ..
                    },
                ] if *turn_id == t1
            ),
            "barge-in in Speaking interrupts turn 1 with 40 ms cutoff"
        );
        assert!(
            session.history().is_empty(),
            "interrupted turn does not enter history"
        );
        let speech_start_ms = commit_and_fail(&mut session, [30.0, 31.0], &clock, &mut sink);
        assert_eq!(speech_start_ms, Some(150), "starts at the new voiced frame");
        clock.assert_exhausted();
    }

    #[test]
    fn asymmetric_barge_in_from_waiting_on_background() {
        let mut session = Session::new(test_config()).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 110, 120, 140, 190, 250, 300]);
        let mut sink = RecordingSink::default();

        let t1 = enter_thinking(&mut session, &clock, &mut sink);
        drop(send(
            &mut session,
            SessionEvent::TranscriptReady {
                turn_id: t1,
                text: "Background".to_owned(),
            },
            &clock,
            &mut sink,
        ));
        drop(send(
            &mut session,
            SessionEvent::Responder {
                turn_id: t1,
                event: ResponderEvent::SegmentDone,
            },
            &clock,
            &mut sink,
        ));
        assert_eq!(
            session.state(),
            SessionState::WaitingOnBackground { turn_id: t1 },
            "entered WaitingOnBackground(1)"
        );
        drop(send(&mut session, vad_frame(40.0, 0.9), &clock, &mut sink));
        let barge = send(&mut session, vad_frame(41.0, 0.9), &clock, &mut sink);
        assert!(
            matches!(
                barge.as_slice(),
                [
                    SessionAction::CancelTurn { turn_id },
                    SessionAction::FlushPlayback { .. },
                    SessionAction::TurnFinished {
                        outcome: TurnOutcome::Interrupted,
                        timings: TurnTimings {
                            barge_in_cutoff_ms: Some(50),
                            ..
                        },
                        ..
                    },
                ] if *turn_id == t1
            ),
            "barge-in in WaitingOnBackground interrupts turn 1 with 50 ms cutoff"
        );
        let speech_start_ms = commit_and_fail(&mut session, [40.0, 41.0], &clock, &mut sink);
        assert_eq!(speech_start_ms, Some(140), "starts at the new voiced frame");
        clock.assert_exhausted();
    }

    #[test]
    fn stale_turn_id_events_are_dropped_in_idle_user_speaking_and_active_turns() {
        let mut session = Session::new(test_config()).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100]);
        let mut sink = RecordingSink::default();

        let stale_id = TurnId::new(99);
        let turn_scoped = [
            SessionEvent::TranscriptReady {
                turn_id: stale_id,
                text: "x".to_owned(),
            },
            SessionEvent::Responder {
                turn_id: stale_id,
                event: ResponderEvent::TextDelta("x".to_owned()),
            },
            SessionEvent::Responder {
                turn_id: stale_id,
                event: ResponderEvent::ToolCall {
                    id: "1".to_owned(),
                    name: "n".to_owned(),
                    arguments_json: "{}".to_owned(),
                },
            },
            SessionEvent::Responder {
                turn_id: stale_id,
                event: ResponderEvent::SegmentDone,
            },
            SessionEvent::Responder {
                turn_id: stale_id,
                event: ResponderEvent::TurnComplete,
            },
            SessionEvent::TtsFirstAudio { turn_id: stale_id },
            SessionEvent::DacFirstSample { turn_id: stale_id },
            SessionEvent::PlaybackDrained { turn_id: stale_id },
            SessionEvent::TurnFailed {
                turn_id: stale_id,
                reason: "boom".to_owned(),
            },
        ];
        for ev in &turn_scoped {
            assert!(
                send(&mut session, ev.clone(), &clock, &mut sink).is_empty(),
                "Idle drops turn-scoped event {ev:?}"
            );
        }
        assert!(sink.records.is_empty(), "Idle drop emits no transitions");

        // Advance to UserSpeaking (pre-roll + 2 onset frames) and verify all 9 events are dropped.
        drop(send(&mut session, vad_frame(1.0, 0.1), &clock, &mut sink));
        drop(send(&mut session, vad_frame(2.0, 0.1), &clock, &mut sink));
        drop(send(&mut session, vad_frame(3.0, 0.8), &clock, &mut sink));
        drop(send(&mut session, vad_frame(4.0, 0.8), &clock, &mut sink));
        assert_eq!(
            session.state(),
            SessionState::UserSpeaking,
            "session entered UserSpeaking"
        );
        for ev in &turn_scoped {
            assert!(
                send(&mut session, ev.clone(), &clock, &mut sink).is_empty(),
                "UserSpeaking drops turn-scoped event {ev:?}"
            );
        }
        assert_eq!(
            sink.records.len(),
            1,
            "UserSpeaking drops emit no transitions"
        );

        // Commit to Thinking and verify mismatched turn_id is dropped.
        for tag in [5.0_f32, 6.0, 7.0] {
            drop(send(&mut session, vad_frame(tag, 0.2), &clock, &mut sink));
        }
        for ev in &turn_scoped {
            assert!(
                send(&mut session, ev.clone(), &clock, &mut sink).is_empty(),
                "active turn drops mismatched turn_id {ev:?}"
            );
        }
        clock.assert_exhausted();
    }

    #[test]
    fn empty_transcript_and_turn_failed_reset_to_idle() {
        let mut session = Session::new(test_config()).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 120, 200, 232, 300, 350, 400]);
        let mut sink = RecordingSink::default();

        let t1 = enter_thinking(&mut session, &clock, &mut sink);
        let empty_actions = session.handle_event(
            SessionEvent::TranscriptReady {
                turn_id: t1,
                text: "  \n\t ".to_owned(),
            },
            &clock,
            &mut sink,
        );
        assert_eq!(
            empty_actions,
            vec![SessionAction::TurnFinished {
                turn_id: t1,
                outcome: TurnOutcome::EmptyTranscript,
                timings: TurnTimings {
                    speech_start_ms: Some(10),
                    vad_end_ms: Some(100),
                    stt_done_ms: Some(120),
                    ..TurnTimings::default()
                },
            }],
            "whitespace transcript finishes with EmptyTranscript"
        );
        assert_eq!(session.state(), SessionState::Idle, "returns to Idle");

        let t2 = enter_thinking(&mut session, &clock, &mut sink);
        drop(session.handle_event(
            SessionEvent::TranscriptReady {
                turn_id: t2,
                text: "Second".to_owned(),
            },
            &clock,
            &mut sink,
        ));
        let failed = session.handle_event(
            SessionEvent::TurnFailed {
                turn_id: t2,
                reason: "ollama offline".to_owned(),
            },
            &clock,
            &mut sink,
        );
        assert_eq!(
            failed,
            vec![SessionAction::TurnFinished {
                turn_id: t2,
                outcome: TurnOutcome::Failed,
                timings: TurnTimings {
                    speech_start_ms: Some(200),
                    vad_end_ms: Some(300),
                    stt_done_ms: Some(350),
                    ..TurnTimings::default()
                },
            }],
            "TurnFailed resets to Idle and emits TurnFinished(Failed)"
        );
        assert!(
            session.history().is_empty(),
            "failed turn must not pollute ConversationHistory"
        );
        clock.assert_exhausted();
    }

    #[test]
    fn multi_turn_history_eviction_and_transcript_ready_in_speaking_ignored() {
        let mut session = Session::new(test_config()).expect("valid config");
        let mut sink = RecordingSink::default();
        // Run 3 complete turns with max_history_turns = 2 so turn 1 is evicted.
        for idx in 1_u64..=3 {
            let base = idx.saturating_mul(1000);
            let clock = FakeClock::scripted([
                base,
                base.saturating_add(10),
                base.saturating_add(20),
                base.saturating_add(30),
                base.saturating_add(40),
                base.saturating_add(50),
                base.saturating_add(60),
            ]);
            let tid = enter_thinking(&mut session, &clock, &mut sink);
            let user = format!("u{idx}");
            let assistant = format!("a{idx}.");
            let start = session.handle_event(
                SessionEvent::TranscriptReady {
                    turn_id: tid,
                    text: user,
                },
                &clock,
                &mut sink,
            );
            assert_eq!(start.len(), 1, "StartResponse emitted");
            drop(session.handle_event(
                SessionEvent::Responder {
                    turn_id: tid,
                    event: ResponderEvent::TextDelta(assistant),
                },
                &clock,
                &mut sink,
            ));
            drop(session.handle_event(
                SessionEvent::TtsFirstAudio { turn_id: tid },
                &clock,
                &mut sink,
            ));
            // TranscriptReady arriving once already Speaking is ignored.
            assert!(
                session
                    .handle_event(
                        SessionEvent::TranscriptReady {
                            turn_id: tid,
                            text: "late".to_owned(),
                        },
                        &clock,
                        &mut sink,
                    )
                    .is_empty(),
                "TranscriptReady in Speaking state is ignored"
            );
            drop(session.handle_event(
                SessionEvent::Responder {
                    turn_id: tid,
                    event: ResponderEvent::TurnComplete,
                },
                &clock,
                &mut sink,
            ));
            let done = session.handle_event(
                SessionEvent::PlaybackDrained { turn_id: tid },
                &clock,
                &mut sink,
            );
            assert_eq!(done.len(), 1, "TurnFinished emitted");
            clock.assert_exhausted();
        }

        assert_eq!(
            session.history().messages(),
            &[
                ChatMessage::user("u2"),
                ChatMessage::assistant("a2."),
                ChatMessage::user("u3"),
                ChatMessage::assistant("a3."),
            ],
            "history retains latest 2 complete exchanges and starts with User"
        );
    }

    #[test]
    fn drained_first_immediate_segment_and_turn_complete() {
        let mut session = Session::new(test_config()).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 110, 120, 130, 140, 150, 160]);
        let mut sink = RecordingSink::default();

        let t1 = enter_thinking(&mut session, &clock, &mut sink);
        for ev in [
            SessionEvent::TranscriptReady {
                turn_id: t1,
                text: "hi".to_owned(),
            },
            SessionEvent::Responder {
                turn_id: t1,
                event: ResponderEvent::TextDelta("First.".to_owned()),
            },
            SessionEvent::TtsFirstAudio { turn_id: t1 },
            SessionEvent::PlaybackDrained { turn_id: t1 },
            SessionEvent::Responder {
                turn_id: t1,
                event: ResponderEvent::SegmentDone,
            },
            SessionEvent::Responder {
                turn_id: t1,
                event: ResponderEvent::TextDelta("Second.".to_owned()),
            },
            SessionEvent::TtsFirstAudio { turn_id: t1 },
            SessionEvent::PlaybackDrained { turn_id: t1 },
        ] {
            drop(send(&mut session, ev, &clock, &mut sink));
        }
        let done = send(
            &mut session,
            SessionEvent::Responder {
                turn_id: t1,
                event: ResponderEvent::TurnComplete,
            },
            &clock,
            &mut sink,
        );
        assert!(
            matches!(
                done.as_slice(),
                [SessionAction::TurnFinished {
                    outcome: TurnOutcome::Completed,
                    ..
                }]
            ),
            "drained TurnComplete finishes turn immediately"
        );
        assert_eq!(
            sink.records,
            vec![
                (SessionState::Idle, SessionState::UserSpeaking, 42),
                (
                    SessionState::UserSpeaking,
                    SessionState::Thinking { turn_id: t1 },
                    100
                ),
                (
                    SessionState::Thinking { turn_id: t1 },
                    SessionState::Speaking { turn_id: t1 },
                    130
                ),
                (
                    SessionState::Speaking { turn_id: t1 },
                    SessionState::WaitingOnBackground { turn_id: t1 },
                    140
                ),
                (
                    SessionState::WaitingOnBackground { turn_id: t1 },
                    SessionState::Speaking { turn_id: t1 },
                    150
                ),
                (
                    SessionState::Speaking { turn_id: t1 },
                    SessionState::Idle,
                    160
                ),
            ],
            "exact drained-first transition sequence recorded"
        );
        clock.assert_exhausted();
    }

    #[test]
    fn speaking_turn_failed_discards_partial_state_and_resets_splitter() {
        let mut session = Session::new(test_config()).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 110, 120, 130, 140, 200, 210, 220, 230, 240]);
        let mut sink = RecordingSink::default();

        let t1 = enter_thinking(&mut session, &clock, &mut sink);
        drop(send(
            &mut session,
            SessionEvent::TranscriptReady {
                turn_id: t1,
                text: "one".to_owned(),
            },
            &clock,
            &mut sink,
        ));
        drop(send(
            &mut session,
            SessionEvent::Responder {
                turn_id: t1,
                event: ResponderEvent::TextDelta("Part1. partial".to_owned()),
            },
            &clock,
            &mut sink,
        ));
        drop(send(
            &mut session,
            SessionEvent::TtsFirstAudio { turn_id: t1 },
            &clock,
            &mut sink,
        ));
        let failed = send(
            &mut session,
            SessionEvent::TurnFailed {
                turn_id: t1,
                reason: "tts crashed".to_owned(),
            },
            &clock,
            &mut sink,
        );
        assert!(
            matches!(
                failed.as_slice(),
                [SessionAction::TurnFinished {
                    outcome: TurnOutcome::Failed,
                    ..
                }]
            ),
            "TurnFailed in Speaking resets to Idle with Failed outcome"
        );
        assert_eq!(session.state(), SessionState::Idle, "back to Idle");
        assert!(session.history().is_empty(), "failed turn not in history");

        // Next turn starts with clean first-clause mode in ClauseSplitter ("short," stays buffered).
        let t2 = enter_thinking(&mut session, &clock, &mut sink);
        drop(send(
            &mut session,
            SessionEvent::TranscriptReady {
                turn_id: t2,
                text: "two".to_owned(),
            },
            &clock,
            &mut sink,
        ));
        assert!(
            send(
                &mut session,
                SessionEvent::Responder {
                    turn_id: t2,
                    event: ResponderEvent::TextDelta("short,".to_owned()),
                },
                &clock,
                &mut sink,
            )
            .is_empty(),
            "ClauseSplitter was reset to first-clause mode after TurnFailed"
        );
        clock.assert_exhausted();
    }

    fn enter_speaking(
        session: &mut Session,
        clock: &FakeClock,
        sink: &mut RecordingSink,
        text: &str,
    ) -> TurnId {
        let turn_id = enter_thinking(session, clock, sink);
        drop(send(
            session,
            SessionEvent::TranscriptReady {
                turn_id,
                text: "Prompt".to_owned(),
            },
            clock,
            sink,
        ));
        drop(send(
            session,
            SessionEvent::Responder {
                turn_id,
                event: ResponderEvent::TextDelta(text.to_owned()),
            },
            clock,
            sink,
        ));
        drop(send(
            session,
            SessionEvent::TtsFirstAudio { turn_id },
            clock,
            sink,
        ));
        assert_eq!(
            session.state(),
            SessionState::Speaking { turn_id },
            "session entered Speaking"
        );
        turn_id
    }

    #[test]
    fn speaking_backchannel_ducks_and_restores_without_cancelling_turn() {
        let cfg = SessionConfig {
            barge_in_duck_frames: 3,
            barge_in_voiced_frames: 7,
            ..test_config()
        };
        let mut session = Session::new(cfg).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 110, 120, 130, 140, 200]);
        let mut sink = RecordingSink::default();

        let t1 = enter_speaking(
            &mut session,
            &clock,
            &mut sink,
            "Here is a long answer. More",
        );
        drop(send(&mut session, vad_frame(10.0, 0.1), &clock, &mut sink));
        drop(send(&mut session, vad_frame(11.0, 0.1), &clock, &mut sink));

        // Frames 1..3 build up to duck threshold; frame 3 emits SetPlaybackDucking(true).
        assert!(
            send(&mut session, vad_frame(12.0, 0.8), &clock, &mut sink).is_empty(),
            "duck frame 1 emits no action"
        );
        assert!(
            send(&mut session, vad_frame(13.0, 0.8), &clock, &mut sink).is_empty(),
            "duck frame 2 emits no action"
        );
        assert_eq!(
            send(&mut session, vad_frame(14.0, 0.8), &clock, &mut sink),
            vec![SessionAction::SetPlaybackDucking {
                turn_id: t1,
                ducked: true,
            }],
            "duck frame 3 emits SetPlaybackDucking(true)"
        );
        assert!(
            send(&mut session, vad_frame(15.0, 0.8), &clock, &mut sink).is_empty(),
            "frame 4 stays ducked without duplicate SetPlaybackDucking(true)"
        );
        assert!(
            send(&mut session, vad_frame(16.0, 0.8), &clock, &mut sink).is_empty(),
            "frame 5 stays ducked without confirming barge-in"
        );

        // Dropping below threshold unducks once and keeps Turn 1 active.
        assert_eq!(
            send(&mut session, vad_frame(17.0, 0.2), &clock, &mut sink),
            vec![SessionAction::SetPlaybackDucking {
                turn_id: t1,
                ducked: false,
            }],
            "non-voiced frame after backchannel emits SetPlaybackDucking(false)"
        );
        assert!(
            send(&mut session, vad_frame(18.0, 0.2), &clock, &mut sink).is_empty(),
            "subsequent non-voiced frame does not duplicate unduck"
        );
        assert_eq!(
            session.state(),
            SessionState::Speaking { turn_id: t1 },
            "backchannel keeps turn 1 in Speaking"
        );

        // Complete Turn 1 cleanly.
        drop(send(
            &mut session,
            SessionEvent::Responder {
                turn_id: t1,
                event: ResponderEvent::TurnComplete,
            },
            &clock,
            &mut sink,
        ));
        let done = send(
            &mut session,
            SessionEvent::PlaybackDrained { turn_id: t1 },
            &clock,
            &mut sink,
        );
        assert!(
            matches!(
                done.as_slice(),
                [SessionAction::TurnFinished {
                    outcome: TurnOutcome::Completed,
                    ..
                }]
            ),
            "Turn 1 completes cleanly without extra unduck"
        );
        clock.assert_exhausted();
    }

    #[test]
    fn non_speaking_states_never_duck_and_mid_streak_speaking_ducks() {
        let cfg = SessionConfig {
            pre_roll_frames: 6,
            barge_in_duck_frames: 2,
            barge_in_voiced_frames: 5,
            ..test_config()
        };
        let mut session = Session::new(cfg).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 120, 140, 160, 180, 200, 220, 240]);
        let mut sink = RecordingSink::default();

        // In Thinking, reaching >= barge_in_duck_frames must NOT duck.
        let t1 = enter_thinking(&mut session, &clock, &mut sink);
        for (tag, prob) in [(20.0, 0.8), (21.0, 0.8), (22.0, 0.8), (23.0, 0.1)] {
            assert!(
                send(&mut session, vad_frame(tag, prob), &clock, &mut sink).is_empty(),
                "Thinking frame {tag} must never duck or unduck"
            );
        }

        // In WaitingOnBackground, reaching >= barge_in_duck_frames must NOT duck either.
        drop(send(
            &mut session,
            SessionEvent::TranscriptReady {
                turn_id: t1,
                text: "Check".to_owned(),
            },
            &clock,
            &mut sink,
        ));
        drop(send(
            &mut session,
            SessionEvent::Responder {
                turn_id: t1,
                event: ResponderEvent::SegmentDone,
            },
            &clock,
            &mut sink,
        ));
        assert_eq!(
            session.state(),
            SessionState::WaitingOnBackground { turn_id: t1 },
            "entered WaitingOnBackground"
        );
        for (tag, prob) in [(24.0, 0.8), (25.0, 0.8), (26.0, 0.1)] {
            assert!(
                send(&mut session, vad_frame(tag, prob), &clock, &mut sink).is_empty(),
                "WaitingOnBackground frame {tag} must never duck or unduck"
            );
        }

        // Mid-streak entry into Speaking: build 2 frames (>= duck=2) in WaitingOnBackground,
        // then TtsFirstAudio moves to Speaking, and frame 3 ducks immediately.
        drop(send(&mut session, vad_frame(30.0, 0.8), &clock, &mut sink));
        drop(send(&mut session, vad_frame(31.0, 0.8), &clock, &mut sink));
        drop(send(
            &mut session,
            SessionEvent::Responder {
                turn_id: t1,
                event: ResponderEvent::TextDelta("Done.".to_owned()),
            },
            &clock,
            &mut sink,
        ));
        drop(send(
            &mut session,
            SessionEvent::TtsFirstAudio { turn_id: t1 },
            &clock,
            &mut sink,
        ));
        assert_eq!(
            send(&mut session, vad_frame(32.0, 0.8), &clock, &mut sink),
            vec![SessionAction::SetPlaybackDucking {
                turn_id: t1,
                ducked: true,
            }],
            "mid-streak transition into Speaking ducks on next voiced frame"
        );
        assert_eq!(
            send(&mut session, vad_frame(33.0, 0.1), &clock, &mut sink),
            vec![SessionAction::SetPlaybackDucking {
                turn_id: t1,
                ducked: false,
            }],
            "drop unducks"
        );
        clock.assert_exhausted();
    }

    #[test]
    fn backchannel_folds_streak_into_preroll_and_confirmed_barge_in_preserves_all_frames() {
        let cfg = SessionConfig {
            pre_roll_frames: 6,
            barge_in_duck_frames: 2,
            barge_in_voiced_frames: 5,
            ..test_config()
        };
        let mut session = Session::new(cfg).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 110, 120, 130, 140, 160, 180, 200]);
        let mut sink = RecordingSink::default();

        let t1 = enter_speaking(&mut session, &clock, &mut sink, "Long reply.");
        drop(send(&mut session, vad_frame(26.0, 0.1), &clock, &mut sink));

        // 3-frame backchannel ducks at frame 2 and drops at frame 4 -> [30, 31, 32, 33] fold into pre_roll.
        assert!(
            send(&mut session, vad_frame(30.0, 0.8), &clock, &mut sink).is_empty(),
            "backchannel frame 1"
        );
        assert_eq!(
            send(&mut session, vad_frame(31.0, 0.8), &clock, &mut sink),
            vec![SessionAction::SetPlaybackDucking {
                turn_id: t1,
                ducked: true,
            }],
            "backchannel frame 2 ducks"
        );
        assert!(
            send(&mut session, vad_frame(32.0, 0.8), &clock, &mut sink).is_empty(),
            "backchannel frame 3 stays ducked"
        );
        assert_eq!(
            send(&mut session, vad_frame(33.0, 0.1), &clock, &mut sink),
            vec![SessionAction::SetPlaybackDucking {
                turn_id: t1,
                ducked: false,
            }],
            "drop unducks and folds backchannel into pre_roll"
        );

        // Confirm barge-in across 5 voiced frames [34..38].
        assert!(
            send(&mut session, vad_frame(34.0, 0.8), &clock, &mut sink).is_empty(),
            "new streak 1"
        );
        assert_eq!(
            send(&mut session, vad_frame(35.0, 0.8), &clock, &mut sink),
            vec![SessionAction::SetPlaybackDucking {
                turn_id: t1,
                ducked: true,
            }],
            "new streak 2 ducks"
        );
        for tag in [36.0_f32, 37.0] {
            assert!(
                send(&mut session, vad_frame(tag, 0.8), &clock, &mut sink).is_empty(),
                "new streak {tag} stays ducked"
            );
        }
        let confirm = send(&mut session, vad_frame(38.0, 0.8), &clock, &mut sink);
        assert!(
            matches!(
                confirm.as_slice(),
                [
                    SessionAction::CancelTurn { .. },
                    SessionAction::FlushPlayback { .. },
                    SessionAction::TurnFinished {
                        outcome: TurnOutcome::Interrupted,
                        ..
                    },
                ]
            ),
            "confirmed barge-in emits Cancel, Flush, TurnFinished without extra unduck"
        );

        for tag in [39.0_f32, 40.0] {
            drop(send(&mut session, vad_frame(tag, 0.1), &clock, &mut sink));
        }
        let commit = send(&mut session, vad_frame(41.0, 0.1), &clock, &mut sink);
        let expected_pcm: Vec<f32> = [
            26.0_f32, 30.0, 31.0, 32.0, 33.0, 34.0, 35.0, 36.0, 37.0, 38.0, 39.0, 40.0, 41.0,
        ]
        .into_iter()
        .flat_map(|tag| [tag; 4])
        .collect();
        assert_eq!(
            commit,
            vec![SessionAction::TranscribeUtterance {
                turn_id: TurnId::new(2),
                pcm: expected_pcm,
                sample_rate_hz: 16_000,
            }],
            "Turn 2 preserves folded backchannel pre-roll plus all barge-in streak frames"
        );
        assert!(
            send(&mut session, vad_frame(42.0, 0.1), &clock, &mut sink).is_empty(),
            "Turn 2 starts unducked"
        );
        clock.assert_exhausted();
    }

    #[test]
    fn equal_duck_and_confirm_thresholds_skip_ducking_and_confirm_directly() {
        let cfg = SessionConfig {
            barge_in_duck_frames: 3,
            barge_in_voiced_frames: 3,
            ..test_config()
        };
        let mut session = Session::new(cfg).expect("valid config");
        let clock = FakeClock::scripted([10, 42, 100, 110, 120, 130, 140, 180]);
        let mut sink = RecordingSink::default();

        let t1 = enter_speaking(&mut session, &clock, &mut sink, "Hello world. More");
        assert!(
            send(&mut session, vad_frame(1.0, 0.8), &clock, &mut sink).is_empty(),
            "frame 1 below threshold"
        );
        assert!(
            send(&mut session, vad_frame(2.0, 0.8), &clock, &mut sink).is_empty(),
            "frame 2 below threshold"
        );
        let confirm = send(&mut session, vad_frame(3.0, 0.8), &clock, &mut sink);
        assert!(
            matches!(
                confirm.as_slice(),
                [
                    SessionAction::CancelTurn { turn_id },
                    SessionAction::FlushPlayback { .. },
                    SessionAction::TurnFinished {
                        outcome: TurnOutcome::Interrupted,
                        ..
                    },
                ] if *turn_id == t1
            ),
            "equal duck and confirm threshold jumps straight to barge-in without ducking"
        );
        clock.assert_exhausted();
    }

    fn enter_ducked_speaking(
        cfg: SessionConfig,
        clock: &FakeClock,
        sink: &mut RecordingSink,
        text: &str,
    ) -> (Session, TurnId) {
        let mut session = Session::new(cfg).expect("valid config");
        let t1 = enter_speaking(&mut session, clock, sink, text);
        drop(send(&mut session, vad_frame(1.0, 0.8), clock, sink));
        assert_eq!(
            send(&mut session, vad_frame(2.0, 0.8), clock, sink),
            vec![SessionAction::SetPlaybackDucking {
                turn_id: t1,
                ducked: true,
            }],
            "ducked while Speaking"
        );
        (session, t1)
    }

    #[test]
    fn leaving_speaking_while_ducked_on_completion_emits_unduck() {
        let cfg = SessionConfig {
            barge_in_duck_frames: 2,
            barge_in_voiced_frames: 5,
            ..test_config()
        };

        // 1. Natural completion via TurnComplete (after PlaybackDrained).
        {
            let clock = FakeClock::scripted([10, 42, 100, 110, 120, 130, 140, 150]);
            let mut sink = RecordingSink::default();
            let mut session = Session::new(cfg).expect("valid config");
            let t1 = enter_speaking(&mut session, &clock, &mut sink, "Hello.");
            drop(send(
                &mut session,
                SessionEvent::PlaybackDrained { turn_id: t1 },
                &clock,
                &mut sink,
            ));
            drop(send(&mut session, vad_frame(1.0, 0.8), &clock, &mut sink));
            assert_eq!(
                send(&mut session, vad_frame(2.0, 0.8), &clock, &mut sink),
                vec![SessionAction::SetPlaybackDucking {
                    turn_id: t1,
                    ducked: true,
                }],
                "ducked while Speaking"
            );
            let done = send(
                &mut session,
                SessionEvent::Responder {
                    turn_id: t1,
                    event: ResponderEvent::TurnComplete,
                },
                &clock,
                &mut sink,
            );
            assert!(
                matches!(
                    done.as_slice(),
                    [
                        SessionAction::SetPlaybackDucking {
                            turn_id,
                            ducked: false,
                        },
                        SessionAction::TurnFinished {
                            outcome: TurnOutcome::Completed,
                            ..
                        },
                    ] if *turn_id == t1
                ),
                "TurnComplete while ducked emits unduck before TurnFinished"
            );
            assert_eq!(session.state(), SessionState::Idle, "returned to Idle");
            clock.assert_exhausted();
        }

        // 2. Natural completion via PlaybackDrained (after TurnComplete).
        {
            let clock = FakeClock::scripted([10, 42, 100, 110, 120, 130, 140, 150]);
            let mut sink = RecordingSink::default();
            let mut session = Session::new(cfg).expect("valid config");
            let t1 = enter_speaking(&mut session, &clock, &mut sink, "Hello.");
            drop(send(
                &mut session,
                SessionEvent::Responder {
                    turn_id: t1,
                    event: ResponderEvent::TurnComplete,
                },
                &clock,
                &mut sink,
            ));
            drop(send(&mut session, vad_frame(1.0, 0.8), &clock, &mut sink));
            assert_eq!(
                send(&mut session, vad_frame(2.0, 0.8), &clock, &mut sink),
                vec![SessionAction::SetPlaybackDucking {
                    turn_id: t1,
                    ducked: true,
                }],
                "ducked while Speaking"
            );
            let done = send(
                &mut session,
                SessionEvent::PlaybackDrained { turn_id: t1 },
                &clock,
                &mut sink,
            );
            assert!(
                matches!(
                    done.as_slice(),
                    [
                        SessionAction::SetPlaybackDucking {
                            turn_id,
                            ducked: false,
                        },
                        SessionAction::TurnFinished {
                            outcome: TurnOutcome::Completed,
                            ..
                        },
                    ] if *turn_id == t1
                ),
                "PlaybackDrained(TurnCompleting) while ducked emits unduck before TurnFinished"
            );
            clock.assert_exhausted();
        }
    }

    #[test]
    fn leaving_speaking_while_ducked_on_background_emits_unduck() {
        let cfg = SessionConfig {
            barge_in_duck_frames: 2,
            barge_in_voiced_frames: 5,
            ..test_config()
        };

        // 3. Transition to WaitingOnBackground via SegmentDone (after PlaybackDrained).
        {
            let clock = FakeClock::scripted([10, 42, 100, 110, 120, 130, 140, 150]);
            let mut sink = RecordingSink::default();
            let mut session = Session::new(cfg).expect("valid config");
            let t1 = enter_speaking(&mut session, &clock, &mut sink, "Checking.");
            drop(send(
                &mut session,
                SessionEvent::PlaybackDrained { turn_id: t1 },
                &clock,
                &mut sink,
            ));
            drop(send(&mut session, vad_frame(1.0, 0.8), &clock, &mut sink));
            assert_eq!(
                send(&mut session, vad_frame(2.0, 0.8), &clock, &mut sink),
                vec![SessionAction::SetPlaybackDucking {
                    turn_id: t1,
                    ducked: true,
                }],
                "ducked while Speaking"
            );
            assert_eq!(
                send(
                    &mut session,
                    SessionEvent::Responder {
                        turn_id: t1,
                        event: ResponderEvent::SegmentDone,
                    },
                    &clock,
                    &mut sink,
                ),
                vec![SessionAction::SetPlaybackDucking {
                    turn_id: t1,
                    ducked: false,
                }],
                "SegmentDone transitioning Speaking -> WaitingOnBackground emits unduck"
            );
            assert_eq!(
                session.state(),
                SessionState::WaitingOnBackground { turn_id: t1 },
                "state is WaitingOnBackground"
            );
            assert!(
                send(&mut session, vad_frame(3.0, 0.1), &clock, &mut sink).is_empty(),
                "ducking state was cleared on WaitingOnBackground transition"
            );
            clock.assert_exhausted();
        }

        // 4. Transition to WaitingOnBackground via PlaybackDrained (after SegmentDone).
        {
            let clock = FakeClock::scripted([10, 42, 100, 110, 120, 130, 140, 150]);
            let mut sink = RecordingSink::default();
            let mut session = Session::new(cfg).expect("valid config");
            let t1 = enter_speaking(&mut session, &clock, &mut sink, "Checking.");
            drop(send(
                &mut session,
                SessionEvent::Responder {
                    turn_id: t1,
                    event: ResponderEvent::SegmentDone,
                },
                &clock,
                &mut sink,
            ));
            drop(send(&mut session, vad_frame(1.0, 0.8), &clock, &mut sink));
            assert_eq!(
                send(&mut session, vad_frame(2.0, 0.8), &clock, &mut sink),
                vec![SessionAction::SetPlaybackDucking {
                    turn_id: t1,
                    ducked: true,
                }],
                "ducked while Speaking"
            );
            assert_eq!(
                send(
                    &mut session,
                    SessionEvent::PlaybackDrained { turn_id: t1 },
                    &clock,
                    &mut sink,
                ),
                vec![SessionAction::SetPlaybackDucking {
                    turn_id: t1,
                    ducked: false,
                }],
                "PlaybackDrained(SegmentClosing) transitioning Speaking -> WaitingOnBackground emits unduck"
            );
            assert_eq!(
                session.state(),
                SessionState::WaitingOnBackground { turn_id: t1 },
                "state is WaitingOnBackground"
            );
            clock.assert_exhausted();
        }
    }

    #[test]
    fn leaving_speaking_while_ducked_on_failure_emits_unduck() {
        let cfg = SessionConfig {
            barge_in_duck_frames: 2,
            barge_in_voiced_frames: 5,
            ..test_config()
        };
        let clock = FakeClock::scripted([10, 42, 100, 110, 120, 130, 140, 150]);
        let mut sink = RecordingSink::default();
        let (mut session, t1) = enter_ducked_speaking(cfg, &clock, &mut sink, "Hello.");
        let failed = send(
            &mut session,
            SessionEvent::TurnFailed {
                turn_id: t1,
                reason: "boom".to_owned(),
            },
            &clock,
            &mut sink,
        );
        assert!(
            matches!(
                failed.as_slice(),
                [
                    SessionAction::SetPlaybackDucking {
                        turn_id,
                        ducked: false,
                    },
                    SessionAction::TurnFinished {
                        outcome: TurnOutcome::Failed,
                        ..
                    },
                ] if *turn_id == t1
            ),
            "TurnFailed while ducked emits unduck before TurnFinished(Failed)"
        );
        clock.assert_exhausted();
    }
}
