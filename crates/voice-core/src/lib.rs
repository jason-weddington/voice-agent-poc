//! Pure, deterministic duplex voice conversation state machine, clause splitter, and synchronous ports.
//!
//! `voice-core` contains zero I/O, zero async runtimes, zero OS/audio/ML crates, and zero wall-clock dependencies.
//!
//! # Examples
//!
//! ```
//! use voice_core::ports::{Clock, EventSink};
//! use voice_core::{
//!     ResponderEvent, Session, SessionAction, SessionConfig, SessionEvent, SessionState,
//! };
//!
//! struct FixedClock(u64);
//! impl Clock for FixedClock {
//!     fn now_ms(&self) -> u64 {
//!         self.0
//!     }
//! }
//!
//! struct NoopSink;
//! impl EventSink for NoopSink {
//!     fn on_transition(&mut self, _prev: SessionState, _next: SessionState, _ms: u64) {}
//! }
//!
//! let mut config = SessionConfig::default();
//! config.frame_samples = 4;
//! config.pre_roll_frames = 1;
//! config.onset_voiced_frames = 1;
//! config.silence_hysteresis_frames = 1;
//!
//! let mut session = Session::new(config)?;
//! let clock = FixedClock(10);
//! let mut sink = NoopSink;
//!
//! let _ = session.handle_event(
//!     SessionEvent::VadFrame {
//!         samples: vec![0.1; 4],
//!         speech_prob: 0.9,
//!     },
//!     &clock,
//!     &mut sink,
//! );
//! assert_eq!(session.state(), SessionState::UserSpeaking, "voiced frame enters UserSpeaking");
//!
//! let commit_actions = session.handle_event(
//!     SessionEvent::VadFrame {
//!         samples: vec![0.0; 4],
//!         speech_prob: 0.1,
//!     },
//!     &clock,
//!     &mut sink,
//! );
//! let turn_id = match commit_actions.first() {
//!     Some(SessionAction::TranscribeUtterance { turn_id, .. }) => *turn_id,
//!     other => panic!("expected TranscribeUtterance, got {other:?}"),
//! };
//!
//! let _ = session.handle_event(
//!     SessionEvent::TranscriptReady {
//!         turn_id,
//!         text: "Hello!".to_owned(),
//!     },
//!     &clock,
//!     &mut sink,
//! );
//! let _ = session.handle_event(
//!     SessionEvent::Responder {
//!         turn_id,
//!         event: ResponderEvent::TextDelta("Hi there.".to_owned()),
//!     },
//!     &clock,
//!     &mut sink,
//! );
//! let _ = session.handle_event(SessionEvent::TtsFirstAudio { turn_id }, &clock, &mut sink);
//! assert_eq!(session.state(), SessionState::Speaking { turn_id }, "TTS audio enters Speaking");
//!
//! let _ = session.handle_event(
//!     SessionEvent::Responder {
//!         turn_id,
//!         event: ResponderEvent::TurnComplete,
//!     },
//!     &clock,
//!     &mut sink,
//! );
//! let _ = session.handle_event(SessionEvent::PlaybackDrained { turn_id }, &clock, &mut sink);
//! assert_eq!(session.state(), SessionState::Idle, "completed turn returns to Idle");
//! # Ok::<(), voice_core::ConfigError>(())
//! ```

pub mod clause;
pub mod config;
pub mod language;
pub mod ports;
pub mod session;
#[cfg(test)]
mod test_support;
pub mod trim;
pub mod types;

pub use clause::{Clause, ClauseSplitter};
pub use config::{ClauseSplitterConfig, ConfigError, SessionConfig};
pub use language::{Language, ParseLanguageError};
pub use session::Session;
pub use trim::{LOUD_ENDING_DB, ending_level_db, trim_trailing_breath};
pub use types::{
    ChatMessage, ChatRole, ConversationHistory, ResponderEvent, SessionAction, SessionEvent,
    SessionState, TurnId, TurnOutcome, TurnTimings,
};
