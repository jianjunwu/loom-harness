use loom_protocol::{SessionEventParams, SessionResumeParams, SessionSubscribeParams, Snapshot};

/// Result of offering a session event to a [`SessionCursor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorAdvance {
    /// The event was for another session and was ignored.
    Ignored,
    /// The event sequence number was already covered by the cursor.
    Duplicate,
    /// The event continued the log and the cursor moved forward.
    Advanced,
    /// The event left a hole; the cursor was not moved.
    Gap { expected: u64, got: u64 },
}

/// Tracks the last contiguous event sequence observed for one session log
/// epoch. Events are never applied out of order: a gap leaves the cursor
/// unchanged so the caller can request a fresh snapshot or replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCursor {
    pub session_id: String,
    pub log_epoch: u64,
    pub seq: u64,
}

impl SessionCursor {
    /// Seeds a cursor from a loaded snapshot.
    pub fn from_snapshot(snapshot: &Snapshot) -> Self {
        Self {
            session_id: snapshot.session_id.clone(),
            log_epoch: snapshot.log_epoch,
            seq: snapshot.seq,
        }
    }

    /// Offers an event to the cursor.
    pub fn advance(&mut self, params: &SessionEventParams) -> CursorAdvance {
        if params.session_id != self.session_id {
            return CursorAdvance::Ignored;
        }
        if params.seq <= self.seq {
            return CursorAdvance::Duplicate;
        }
        let expected = self.seq.saturating_add(1);
        if params.seq != expected {
            return CursorAdvance::Gap {
                expected,
                got: params.seq,
            };
        }
        self.seq = params.seq;
        CursorAdvance::Advanced
    }

    /// Builds the params for `session/resume` from this cursor.
    pub fn resume(&self) -> SessionResumeParams {
        SessionResumeParams {
            session_id: self.session_id.clone(),
            after_seq: self.seq,
            log_epoch: self.log_epoch,
        }
    }

    /// Builds the params for `session/subscribe` that replay events after the
    /// cursor within its epoch.
    pub fn subscribe(&self) -> SessionSubscribeParams {
        SessionSubscribeParams {
            session_id: self.session_id.clone(),
            after_seq: Some(self.seq),
            log_epoch: Some(self.log_epoch),
        }
    }
}
