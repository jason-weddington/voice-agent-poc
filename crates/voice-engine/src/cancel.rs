//! Lock-free cross-thread turn cancellation token backed by `Arc<AtomicU64>`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use voice_core::TurnId;
use voice_core::ports::CancelCheck;

const NO_ACTIVE_TURN: u64 = 0;

/// Lock-free cancellation probe shared across audio, LLM, and TTS worker threads.
///
/// Sentinel value `0` (`TurnId(0)`) denotes no active turn, so `TurnId(0)` is always
/// treated as cancelled and any non-zero `TurnId` is considered active only while it
/// matches the stored atomic value.
#[derive(Debug, Clone, Default)]
pub struct ActiveTurnCancel {
    active_turn: Arc<AtomicU64>,
}

impl ActiveTurnCancel {
    /// Creates a cancellation token with no active turn (`TurnId(0)` sentinel).
    #[must_use]
    pub fn new() -> Self {
        Self {
            active_turn: Arc::new(AtomicU64::new(NO_ACTIVE_TURN)),
        }
    }

    /// Creates a cancellation token initialized with `turn_id` active.
    #[must_use]
    pub fn with_active(turn_id: TurnId) -> Self {
        Self {
            active_turn: Arc::new(AtomicU64::new(turn_id.get())),
        }
    }

    /// Marks `turn_id` as the sole active turn, cancelling any prior turn.
    pub fn set_active(&self, turn_id: TurnId) {
        self.active_turn.store(turn_id.get(), Ordering::Release);
    }

    /// Cancels `turn_id` if it is currently active, returning `true` when cleared.
    ///
    /// Returns `false` if `turn_id` is `TurnId(0)` or has already been superseded by
    /// another turn so stale cancellations cannot clobber a newer active turn.
    #[must_use]
    pub fn cancel_turn(&self, turn_id: TurnId) -> bool {
        if turn_id.get() == NO_ACTIVE_TURN {
            return false;
        }
        self.active_turn
            .compare_exchange(
                turn_id.get(),
                NO_ACTIVE_TURN,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Clears the active turn so all turns report cancelled.
    pub fn clear(&self) {
        self.active_turn.store(NO_ACTIVE_TURN, Ordering::Release);
    }

    /// Returns the currently active [`TurnId`], or `None` when idle.
    #[must_use]
    pub fn active_turn_id(&self) -> Option<TurnId> {
        match self.active_turn.load(Ordering::Acquire) {
            NO_ACTIVE_TURN => None,
            raw => Some(TurnId::new(raw)),
        }
    }
}

impl CancelCheck for ActiveTurnCancel {
    fn is_cancelled(&self, turn_id: TurnId) -> bool {
        let raw = turn_id.get();
        raw == NO_ACTIVE_TURN || self.active_turn.load(Ordering::Acquire) != raw
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;
    use std::thread;

    use super::*;

    #[test]
    fn default_has_no_active_turn_and_zero_is_always_cancelled() {
        let cancel = ActiveTurnCancel::default();
        assert_eq!(
            cancel.active_turn_id(),
            None,
            "default ActiveTurnCancel starts with no active turn"
        );
        assert!(
            cancel.is_cancelled(TurnId::new(0)),
            "TurnId(0) must always be treated as cancelled when idle"
        );
        assert!(
            cancel.is_cancelled(TurnId::new(1)),
            "TurnId(1) must be cancelled when no turn is active"
        );
        assert!(
            !cancel.cancel_turn(TurnId::new(0)),
            "cancelling TurnId(0) returns false"
        );
    }

    #[test]
    fn set_active_cancel_turn_and_clear_semantics() {
        let turn1 = TurnId::new(1);
        let turn2 = TurnId::new(2);
        let cancel = ActiveTurnCancel::with_active(turn1);

        assert_eq!(
            cancel.active_turn_id(),
            Some(turn1),
            "with_active sets initial turn"
        );
        assert!(!cancel.is_cancelled(turn1), "active turn is not cancelled");
        assert!(
            cancel.is_cancelled(TurnId::new(0)),
            "TurnId(0) remains cancelled even when another turn is active"
        );
        assert!(cancel.is_cancelled(turn2), "inactive turn2 is cancelled");

        cancel.set_active(turn2);
        assert_eq!(
            cancel.active_turn_id(),
            Some(turn2),
            "set_active updates active turn to turn2"
        );
        assert!(
            cancel.is_cancelled(turn1),
            "superseded turn1 reports cancelled"
        );
        assert!(!cancel.is_cancelled(turn2), "turn2 is now active");
        assert!(
            !cancel.cancel_turn(turn1),
            "cancelling stale turn1 must not clear turn2"
        );
        assert!(
            !cancel.is_cancelled(turn2),
            "turn2 must stay active after stale cancel_turn"
        );

        assert!(
            cancel.cancel_turn(turn2),
            "cancelling current turn2 returns true"
        );
        assert_eq!(
            cancel.active_turn_id(),
            None,
            "active_turn_id is None after cancel_turn"
        );
        assert!(cancel.is_cancelled(turn2), "turn2 is now cancelled");

        cancel.set_active(turn1);
        cancel.clear();
        assert_eq!(cancel.active_turn_id(), None, "clear resets active turn");
        assert!(cancel.is_cancelled(turn1), "turn1 cancelled after clear");
    }

    #[test]
    fn cross_thread_cancellation_propagates_via_cloned_handle() {
        let turn = TurnId::new(42);
        let cancel = ActiveTurnCancel::new();
        cancel.set_active(turn);

        let worker_cancel = cancel.clone();
        let started = Arc::new(Barrier::new(2));
        let worker_started = Arc::clone(&started);

        let handle = thread::spawn(move || {
            let _wait: std::sync::BarrierWaitResult = worker_started.wait();
            while !worker_cancel.is_cancelled(turn) {
                thread::yield_now();
            }
            true
        });

        let _wait: std::sync::BarrierWaitResult = started.wait();
        assert!(
            cancel.cancel_turn(turn),
            "main thread cancels turn shared with worker thread"
        );

        let observed_cancel = handle.join().expect("worker thread must join cleanly");
        assert!(
            observed_cancel,
            "worker thread observed cross-thread cancellation"
        );
    }
}
