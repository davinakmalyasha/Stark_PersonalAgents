//! Replay cursors.
//!
//! There is exactly one replay cursor: the durable rollout `seq`. Live `evt_`
//! ids are ephemeral and must never be compared, stored, or resumed from.

use serde::{Deserialize, Serialize};

/// A durable rollout ordinal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DurableSeq(u64);

impl DurableSeq {
    pub const ZERO: Self = Self(0);

    pub fn new(value: u64) -> Self {
        Self(value)
    }

    pub fn get(self) -> u64 {
        self.0
    }
}

impl From<u64> for DurableSeq {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl std::fmt::Display for DurableSeq {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// The exclusive lower bound carried by `?after=`.
///
/// `AfterSeq::default()` means "replay from the beginning". Frames with
/// `seq <= after` are never applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AfterSeq(u64);

impl AfterSeq {
    pub const START: Self = Self(0);

    pub fn new(value: u64) -> Self {
        Self(value)
    }

    pub fn get(self) -> u64 {
        self.0
    }

    pub fn includes(self, seq: DurableSeq) -> bool {
        seq.get() > self.0
    }
}

impl From<u64> for AfterSeq {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

/// Ordering state for one run stream.
///
/// The fields are deliberately separate:
/// - `floor` is the admission watermark (`after_seq` from the 202 response);
/// - `connected` is the watermark announced by `server.connected`;
/// - `applied` is the highest durable ordinal actually folded.
///
/// Catch-up starts at `floor`, never at `connected`: the live subscription is
/// registered at admission, so events between the two are either buffered
/// live or present in the durable log. Starting at `connected` would drop the
/// former.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StreamCursor {
    floor: u64,
    connected: Option<u64>,
    applied: Option<u64>,
}

impl StreamCursor {
    pub fn new(after: AfterSeq) -> Self {
        Self {
            floor: after.get(),
            connected: None,
            applied: None,
        }
    }

    pub fn floor(&self) -> AfterSeq {
        AfterSeq::new(self.floor)
    }

    pub fn connected(&self) -> Option<u64> {
        self.connected
    }

    pub fn applied(&self) -> Option<DurableSeq> {
        self.applied.map(DurableSeq::new)
    }

    /// Record the `server.connected` watermark. A lower announcement never
    /// moves the cursor backwards.
    pub fn observe_connected(&mut self, seq: u64) {
        self.connected = Some(self.connected.map_or(seq, |current| current.max(seq)));
    }

    /// True when this frame advances the replay position.
    pub fn should_apply(&self, seq: DurableSeq) -> bool {
        let seq = seq.get();
        seq > self.floor && self.applied.is_none_or(|applied| seq > applied)
    }

    /// Fold a frame. Idempotent: applying the same ordinal twice is a no-op.
    pub fn apply(&mut self, seq: DurableSeq) {
        if !self.should_apply(seq) {
            return;
        }
        self.applied = Some(
            self.applied
                .map_or(seq.get(), |applied| applied.max(seq.get())),
        );
    }

    /// Exclusive lower bound for a catch-up or reconnect request.
    pub fn resume_after(&self) -> AfterSeq {
        AfterSeq::new(self.applied.unwrap_or(self.floor))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catch_up_starts_at_the_admission_floor() {
        let mut cursor = StreamCursor::new(AfterSeq::new(4));
        cursor.observe_connected(9);
        assert_eq!(cursor.floor(), AfterSeq::new(4));
        assert_eq!(cursor.resume_after(), AfterSeq::new(4));
    }

    #[test]
    fn frames_at_or_below_the_floor_are_not_applied() {
        let mut cursor = StreamCursor::new(AfterSeq::new(4));
        assert!(!cursor.should_apply(DurableSeq::new(4)));
        assert!(cursor.should_apply(DurableSeq::new(5)));
        cursor.apply(DurableSeq::new(5));
        assert_eq!(cursor.applied(), Some(DurableSeq::new(5)));
    }

    #[test]
    fn applying_is_idempotent_and_never_regresses() {
        let mut cursor = StreamCursor::new(AfterSeq::START);
        cursor.apply(DurableSeq::new(7));
        cursor.apply(DurableSeq::new(7));
        cursor.apply(DurableSeq::new(6));
        assert_eq!(cursor.applied(), Some(DurableSeq::new(7)));
        assert_eq!(cursor.resume_after(), AfterSeq::new(7));
    }

    #[test]
    fn a_late_connected_watermark_does_not_move_the_cursor_backwards() {
        let mut cursor = StreamCursor::new(AfterSeq::START);
        cursor.observe_connected(8);
        cursor.observe_connected(3);
        assert_eq!(cursor.connected(), Some(8));
    }
}
