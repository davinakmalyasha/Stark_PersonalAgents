//! Machine-driven run driver.
//!
//! Follows `vendor/opencode` `packages/core/src/session/run-coordinator.ts`
//! (busy period / doorbell) and `execution.ts` (write-ahead claim, terminal
//! settlement), executed through `shared/stark-protocol`'s
//! [`stark_protocol::RunRecoveryMachine`]:
//!
//! ```text
//! after_seq floor -> server.connected watermark -> durable catch-up
//!   -> buffered live handoff (deduped) -> terminal reconciliation
//! ```
//!
//! The previous drivers hand-rolled this ordering with `done`/`dead` bools,
//! an `attempts` counter and a `synced` flag. That soup is gone: this struct
//! owns the machine plus the buffered live frames, and the transport loops in
//! `rune_transcript.rs` only execute the [`stark_protocol::RecoveryEffect`]s
//! it returns. Stark-owned concepts (multi-agent, island/live, cloud, group)
//! never enter this module; only inbox `delivery` and the wire taxonomy do.

use serde_json::Value;
use stark_protocol::{
    DurableSeq, RecoveryEffect, RecoveryEvent, RunId, RunRecoveryMachine, RunStatus,
};

use crate::stream::SseFrame;

/// Live frames held while the durable replay catches up, in arrival order.
/// Drained (deduped by the machine) on `log.synced`.
pub struct RunDriver {
    machine: RunRecoveryMachine,
    buffered: Vec<SseFrame>,
}

impl RunDriver {
    pub fn new() -> Self {
        Self {
            machine: RunRecoveryMachine::new(),
            buffered: Vec::new(),
        }
    }

    pub fn is_terminal(&self) -> bool {
        self.machine.is_terminal()
    }

    /// True while a catch-up fetch is outstanding: the next loop pass must
    /// replay `/log` before reading more live frames, or buffered frames
    /// would wait behind an open stream forever.
    pub fn needs_catch_up(&self) -> bool {
        matches!(
            self.machine.state(),
            stark_protocol::RecoveryState::CatchingUp { .. }
        )
    }

    /// True before the first `server.connected`: the next connection is the
    /// handshake, which closes right after the watermark so the thread is
    /// free for the durable catch-up.
    pub fn is_connecting(&self) -> bool {
        matches!(
            self.machine.state(),
            stark_protocol::RecoveryState::Connecting { .. } | stark_protocol::RecoveryState::Idle
        )
    }

    #[cfg(test)]
    pub fn applied_seq(&self) -> Option<u64> {
        self.machine.applied_seq().map(|seq| seq.get())
    }

    /// Feed `202 CommandAccepted`. Returns the machine's effects
    /// (`ConnectLive` first).
    pub fn accepted(&mut self, run_id: &str, after_seq: u64) -> Vec<RecoveryEffect> {
        self.machine.step(RecoveryEvent::CommandAccepted {
            run_id: RunId::new(run_id),
            after_seq,
        })
    }

    /// Feed `409/4xx CommandRefused`.
    pub fn refused(&mut self, message: String) -> Vec<RecoveryEffect> {
        self.machine.step(RecoveryEvent::CommandRefused { message })
    }

    /// Feed one `server.connected` frame. Returns the machine's effects
    /// (`FetchDurable` first).
    pub fn connected(&mut self, frame: &SseFrame) -> Vec<RecoveryEffect> {
        let (seq, running) = connected_parts(frame);
        self.machine.step(RecoveryEvent::StreamConnected {
            connected_seq: seq,
            running,
        })
    }

    /// Feed one durable `/log` frame. The caller applies the payload when the
    /// returned effects contain `ApplyDurable`.
    pub fn durable(&mut self, frame: &SseFrame) -> Vec<RecoveryEffect> {
        let Some(seq) = frame.seq else {
            return Vec::new();
        };
        // The canonical durable log closes with `session.execution.*`; the
        // live feed still ends with the transport `done` envelope.
        let terminal = frame_terminal_status(frame).or_else(|| canonical_terminal_status(frame));
        self.machine.step(RecoveryEvent::DurableFrame {
            seq: DurableSeq::new(seq),
            terminal,
        })
    }

    /// Feed `log.synced`. Returns `(effects, frames_to_apply_now)`: the
    /// buffered live frames the machine kept, in order, after the durable
    /// replay.
    pub fn log_synced(&mut self) -> (Vec<RecoveryEffect>, Vec<SseFrame>) {
        let effects = self.machine.step(RecoveryEvent::LogSynced);
        let mut ready: Vec<SseFrame> = Vec::new();
        // The machine emits one `ApplyLive` per kept buffered frame, in order.
        // Frames already covered by the durable replay get no effect and stay
        // dropped here. A terminal live frame carries no durable ordinal and
        // was never stored: the caller synthesises it from the settle effect.
        let mut buffered = std::mem::take(&mut self.buffered);
        for effect in &effects {
            if let RecoveryEffect::ApplyLive { seq } = effect {
                let position = buffered
                    .iter()
                    .position(|frame| frame_seq(frame) == seq.map(|s| s.get()));
                if let Some(index) = position {
                    ready.push(buffered.remove(index));
                }
                // Else: covered by the resync `FetchDurable` in the same
                // effect list (overflow), or a seqless terminal the caller
                // synthesises. Either way nothing to hand back here.
            }
        }
        (effects, ready)
    }

    /// Feed one live `/events` frame. Returns `(effects, apply_now)`: `Some`
    /// when the machine says to render this frame immediately (`Live` state),
    /// `None` when it was buffered for after `log.synced` (`CatchingUp`).
    pub fn live(&mut self, frame: &SseFrame) -> (Vec<RecoveryEffect>, Option<SseFrame>) {
        let event = RecoveryEvent::LiveFrame {
            seq: frame.seq.map(DurableSeq::new),
            terminal: frame_terminal_status(frame),
        };
        let effects = self.machine.step(event);
        let mut apply = false;
        for effect in &effects {
            match effect {
                RecoveryEffect::BufferLive { .. } => {
                    self.buffered.push(frame.clone());
                    // Cap mirrors `LIVE_BUFFER_CAP`: the machine emits
                    // `DropBufferedLive` + resync when full; drop the stored
                    // copy the machine told us to drop.
                    return (effects, None);
                }
                RecoveryEffect::ApplyLive { .. } => apply = true,
                _ => {}
            }
        }
        // A `DropBufferedLive` names the buffered index to remove.
        for effect in &effects {
            if let RecoveryEffect::DropBufferedLive { index } = effect {
                if *index < self.buffered.len() {
                    self.buffered.remove(*index);
                }
            }
        }
        if apply {
            (effects, Some(frame.clone()))
        } else {
            (effects, None)
        }
    }

    /// Feed a closed live stream (EOF before terminal). Returns the machine's
    /// effects (`FetchDurable(resume_after)`).
    pub fn stream_closed(&mut self) -> Vec<RecoveryEffect> {
        self.machine.step(RecoveryEvent::StreamClosed)
    }

    /// Feed the `/api/state` + `/api/runs/active` reconciliation.
    pub fn reconciled(&mut self, status: RunStatus) -> Vec<RecoveryEffect> {
        self.machine.step(RecoveryEvent::Reconciled { status })
    }

    /// Reset for a new chat selection or manual retry. Drivers are per-send
    /// locals today, so this has no production caller yet; it exercises the
    /// machine's Reset event and is kept for the tab model to own one driver
    /// per thread instead of spawning a thread per send.
    #[allow(dead_code)]
    pub fn reset(&mut self) {
        self.machine.step(RecoveryEvent::Reset);
        self.buffered.clear();
    }
}

impl Default for RunDriver {
    fn default() -> Self {
        Self::new()
    }
}

/// `(connected_seq, running)` from a `server.connected` frame.
/// `seq` defaults to 0 when absent: the floor (`after_seq`) still bounds the
/// replay, never the watermark (`command_cursor` in `rune_transcript.rs`).
pub(crate) fn connected_parts(frame: &SseFrame) -> (u64, bool) {
    let seq = frame.data.get("seq").and_then(Value::as_u64).unwrap_or(0);
    let running = frame
        .data
        .get("running")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    (seq, running)
}

/// `run_id` from a `server.connected` frame, when the server sent one.
/// Stark's `chat_events_handler` sends `{chat_id, running, seq, run_id}`;
/// attach drivers (no admission) learn the run here.
#[allow(dead_code)] // native-only caller (wasm attach path is elsewhere)
pub(crate) fn connected_run_id(frame: &SseFrame) -> Option<String> {
    frame
        .data
        .get("run_id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(str::to_string)
}

/// Bounded reconnect budget: the old drivers counted `attempts` in a loose
/// `u32`. This struct makes the budget explicit — `take()` returns false once
/// exhausted — so the loop cannot spin forever on a dead feed.
pub struct RetryBudget {
    left: u32,
}

impl RetryBudget {
    pub fn new(max: u32) -> Self {
        Self { left: max }
    }

    /// Consume one retry. Returns false when the budget is exhausted.
    pub fn take(&mut self) -> bool {
        if self.left == 0 {
            return false;
        }
        self.left -= 1;
        true
    }
}

fn frame_seq(frame: &SseFrame) -> Option<u64> {
    frame.seq
}

/// Terminal status of a live or durable frame, if it ends the run.
/// Follows the server's `done` envelope (`run_done_frame`): `aborted` maps to
/// `Aborted`, `error` to `Error`, anything else with a terminal event to
/// `Complete`. A bare `error` event is always `Error`.
pub(crate) fn frame_terminal_status(frame: &SseFrame) -> Option<RunStatus> {
    match frame.event.as_str() {
        "done" => {
            let status = frame
                .data
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("complete");
            match status {
                "aborted" => Some(RunStatus::Aborted),
                "error" => Some(RunStatus::Error),
                _ => Some(RunStatus::Complete),
            }
        }
        "error" => Some(RunStatus::Error),
        _ => None,
    }
}

/// Terminal status carried by canonical durable `session.execution.*`
/// events in `/api/experimental/session/:id/log`.
pub(crate) fn canonical_terminal_status(frame: &SseFrame) -> Option<RunStatus> {
    match frame.event.as_str() {
        "session.execution.succeeded" => Some(RunStatus::Complete),
        "session.execution.failed" => Some(RunStatus::Error),
        "session.execution.interrupted" => Some(RunStatus::Aborted),
        _ => None,
    }
}

/// Extract `(run_id, after_seq)` from a `202` admission body.
/// Mirrors the old `command_cursor` plus the `run_id` the machine needs.
pub(crate) fn admission_parts(body: &Value) -> Option<(String, u64)> {
    let run_id = body.get("run_id")?.as_str()?.to_string();
    let after_seq = body
        .get("after_seq")
        .or_else(|| body.get("current_seq"))
        .and_then(Value::as_u64)?;
    Some((run_id, after_seq))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frame(event: &str, data: Value, seq: Option<u64>) -> SseFrame {
        SseFrame::new(event, data).with_seq(seq)
    }

    #[test]
    fn admission_connected_durable_live_terminal_orders() {
        let mut driver = RunDriver::new();
        // 202 -> ConnectLive.
        let effects = driver.accepted("run-1", 5);
        assert!(effects.contains(&RecoveryEffect::ConnectLive));
        // server.connected(running) -> FetchDurable(floor).
        let effects = driver.connected(&frame(
            "server.connected",
            json!({"running": true, "seq": 5}),
            None,
        ));
        assert!(effects.contains(&RecoveryEffect::FetchDurable { after_seq: 5 }));
        // A live frame before the replay is buffered, not applied.
        let (effects, apply) =
            driver.live(&frame("delta", json!({"kind": "text", "text": "hi"}), None));
        assert!(effects
            .iter()
            .any(|effect| matches!(effect, RecoveryEffect::BufferLive { .. })));
        assert!(apply.is_none());
        // Durable replay applies in order.
        let effects = driver.durable(&frame(
            "delta",
            json!({"kind": "text", "text": "hi"}),
            Some(6),
        ));
        assert!(effects
            .iter()
            .any(|effect| matches!(effect, RecoveryEffect::ApplyDurable { .. })));
        // log.synced drains the buffered live frame.
        let (effects, ready) = driver.log_synced();
        assert!(effects.contains(&RecoveryEffect::ReplayComplete));
        assert_eq!(ready.len(), 1);
        assert!(!driver.is_terminal());
        // Terminal live frame settles exactly once.
        let (effects, apply) = driver.live(&frame("done", json!({"status": "complete"}), None));
        assert!(effects
            .iter()
            .any(|effect| matches!(effect, RecoveryEffect::Settle { .. })));
        assert!(apply.is_some());
        assert!(driver.is_terminal());
    }

    #[test]
    fn every_frame_type_classifies() {
        // server.connected variants.
        let (seq, running) = connected_parts(&frame(
            "server.connected",
            json!({"running": true, "seq": 7}),
            None,
        ));
        assert_eq!((seq, running), (7, true));
        let (seq, running) = connected_parts(&frame("server.connected", json!({}), None));
        assert_eq!((seq, running), (0, false));
        // Terminal taxonomy.
        assert_eq!(
            frame_terminal_status(&frame("done", json!({"status": "complete"}), None)),
            Some(RunStatus::Complete)
        );
        assert_eq!(
            frame_terminal_status(&frame("done", json!({"status": "aborted"}), None)),
            Some(RunStatus::Aborted)
        );
        assert_eq!(
            frame_terminal_status(&frame("done", json!({"status": "error"}), None)),
            Some(RunStatus::Error)
        );
        assert_eq!(
            frame_terminal_status(&frame("error", json!({"message": "x"}), None)),
            Some(RunStatus::Error)
        );
        assert_eq!(
            frame_terminal_status(&frame("delta", json!({"kind": "text"}), None)),
            None
        );
        assert_eq!(
            frame_terminal_status(&frame("state", json!({}), None)),
            None
        );
        assert_eq!(
            frame_terminal_status(&frame("server.connected", json!({}), None)),
            None
        );
        assert_eq!(
            frame_terminal_status(&frame("log.synced", json!({}), None)),
            None
        );
        // Admission parts.
        let (run_id, after) =
            admission_parts(&json!({"run_id": "r1", "after_seq": 9})).expect("admission");
        assert_eq!((run_id.as_str(), after), ("r1", 9));
        assert!(admission_parts(&json!({"run_id": "r1"})).is_none());
        // Reconciliation settles through the machine: any terminal status
        // ends the driver, and a finished run asks for no further fetch.
        let mut settled = RunDriver::new();
        settled.accepted("r1", 0);
        let effects = settled.reconciled(RunStatus::Complete);
        assert!(effects
            .iter()
            .any(|effect| matches!(effect, RecoveryEffect::Settle { .. })));
        assert!(settled.is_terminal());
    }

    #[test]
    fn duplicate_live_ordinals_drop_after_replay() {
        let mut driver = RunDriver::new();
        driver.accepted("r1", 5);
        driver.connected(&frame(
            "server.connected",
            json!({"running": true, "seq": 5}),
            None,
        ));
        // Live ordinal 6 arrives early and buffers.
        let (_, apply) = driver.live(&frame("delta", json!({"kind": "text"}), Some(6)));
        assert!(apply.is_none());
        // Durable replay covers 6 and 7.
        driver.durable(&frame("delta", json!({"kind": "text"}), Some(6)));
        driver.durable(&frame("delta", json!({"kind": "text"}), Some(7)));
        let (_, ready) = driver.log_synced();
        // Only frames newer than the replay (none here) come back; 6 dedupes.
        assert!(ready.is_empty());
        // A late live copy of 7 is a no-op.
        let (effects, apply) = driver.live(&frame("delta", json!({"kind": "text"}), Some(7)));
        assert!(apply.is_none());
        assert!(effects.is_empty());
        assert_eq!(driver.applied_seq(), Some(7));
    }

    #[test]
    fn closed_stream_resumes_from_the_cursor() {
        let mut driver = RunDriver::new();
        driver.accepted("r1", 0);
        driver.connected(&frame(
            "server.connected",
            json!({"running": true, "seq": 3}),
            None,
        ));
        driver.durable(&frame("delta", json!({"kind": "text"}), Some(3)));
        let effects = driver.stream_closed();
        assert!(effects.contains(&RecoveryEffect::FetchDurable { after_seq: 3 }));
    }

    #[test]
    fn refused_admission_fails() {
        let mut driver = RunDriver::new();
        let effects = driver.refused("busy".to_string());
        assert!(effects
            .iter()
            .any(|effect| matches!(effect, RecoveryEffect::Fail { .. })));
        assert!(driver.is_terminal());
    }
}
