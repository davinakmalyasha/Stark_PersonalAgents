//! Pure run-recovery state machine.
//!
//! The runtime feeds it transport facts and applies the effects it returns.
//! The machine encodes the only ordering the product accepts:
//!
//! ```text
//! after_seq floor
//!   → connected watermark
//!   → durable catch-up (exclusive cursor)
//!   → buffered live handoff (deduped by durable seq)
//!   → terminal reconciliation
//! ```
//!
//! It knows nothing about HTTP, threads, or UI rows, so native and wasm can
//! share the same behaviour and the invariants are testable without a socket.

use crate::cursor::{AfterSeq, DurableSeq, StreamCursor};
use crate::id::RunId;

/// Terminal run status as emitted by the server's `done` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Complete,
    Error,
    Aborted,
}

impl RunStatus {
    pub fn is_success(self) -> bool {
        matches!(self, Self::Complete)
    }
}

/// Live frames may outrun durable replay; they wait here until `log.synced`.
///
/// Terminal frames are never dropped: they evict an older non-terminal frame
/// if the buffer is full.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferedFrame {
    pub seq: Option<DurableSeq>,
    pub terminal: Option<RunStatus>,
}

/// Upper bound for frames received between `server.connected` and
/// `log.synced`. Overflow triggers a durable resync instead of silent loss.
pub const LIVE_BUFFER_CAP: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RecoveryState {
    #[default]
    Idle,
    Connecting {
        run_id: RunId,
        after_seq: AfterSeq,
    },
    CatchingUp {
        run_id: RunId,
        cursor: StreamCursor,
        buffered: Vec<BufferedFrame>,
        needs_resync: bool,
        running: bool,
    },
    Live {
        run_id: RunId,
        cursor: StreamCursor,
        running: bool,
    },
    Settled {
        run_id: RunId,
        status: RunStatus,
    },
    Failed {
        run_id: Option<RunId>,
        message: String,
    },
}

impl RecoveryState {
    pub fn run_id(&self) -> Option<&RunId> {
        match self {
            Self::Idle => None,
            Self::Connecting { run_id, .. }
            | Self::CatchingUp { run_id, .. }
            | Self::Live { run_id, .. }
            | Self::Settled { run_id, .. } => Some(run_id),
            Self::Failed { run_id, .. } => run_id.as_ref(),
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Settled { .. } | Self::Failed { .. })
    }

    pub fn applied_seq(&self) -> Option<DurableSeq> {
        match self {
            Self::CatchingUp { cursor, .. } | Self::Live { cursor, .. } => cursor.applied(),
            Self::Idle | Self::Connecting { .. } | Self::Settled { .. } | Self::Failed { .. } => {
                None
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryEvent {
    /// The `202` arrived with the durable floor the client must replay from.
    CommandAccepted { run_id: RunId, after_seq: u64 },
    /// First frame from `/events`.
    StreamConnected { connected_seq: u64, running: bool },
    /// One durable log frame, in ordinal order.
    DurableFrame {
        seq: DurableSeq,
        terminal: Option<RunStatus>,
    },
    /// End of durable replay.
    LogSynced,
    /// One live frame. `seq` is present only if the transport attached durable
    /// metadata; live chat frames normally have none.
    LiveFrame {
        seq: Option<DurableSeq>,
        terminal: Option<RunStatus>,
    },
    /// The live or durable stream ended before a terminal frame.
    StreamClosed,
    /// `/api/state` (or the active-run probe) says the run settled.
    Reconciled { status: RunStatus },
    /// Admission refused the command.
    CommandRefused { message: String },
    /// User retry or a new chat selection.
    Reset,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryEffect {
    /// Open `/api/chats/{id}/events`; do not apply payloads yet.
    ConnectLive,
    /// Replay `/api/chats/{id}/log?after={after_seq}&follow=0`.
    FetchDurable {
        after_seq: u64,
    },
    /// Apply the durable frame payload (in emission order).
    ApplyDurable {
        seq: DurableSeq,
    },
    /// Apply one live frame payload (in emission order).
    ApplyLive {
        seq: Option<DurableSeq>,
    },
    /// Hold this live frame until `log.synced`; do not render it yet.
    BufferLive {
        seq: Option<DurableSeq>,
    },
    /// The buffer overflowed; remove the buffered frame at this index. A
    /// durable resync replaces the dropped content.
    DropBufferedLive {
        index: usize,
    },
    /// The durable replay is finished; the runtime may close the replay stream.
    ReplayComplete,
    /// No terminal frame was available; ask `/api/state` for the final status.
    FetchState,
    /// Finalise the run with this status.
    Settle {
        status: RunStatus,
    },
    Fail {
        message: String,
    },
}

/// State machine for one admitted run.
#[derive(Debug, Clone, Default)]
pub struct RunRecoveryMachine {
    state: RecoveryState,
}

impl RunRecoveryMachine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn state(&self) -> &RecoveryState {
        &self.state
    }

    pub fn applied_seq(&self) -> Option<DurableSeq> {
        self.state.applied_seq()
    }

    pub fn is_terminal(&self) -> bool {
        self.state.is_terminal()
    }

    /// Advance the machine. Returns effects the runtime must apply in order.
    pub fn step(&mut self, event: RecoveryEvent) -> Vec<RecoveryEffect> {
        let state = std::mem::take(&mut self.state);
        let (next, effects) = transition(state, event);
        self.state = next;
        effects
    }
}

fn transition(state: RecoveryState, event: RecoveryEvent) -> (RecoveryState, Vec<RecoveryEffect>) {
    use RecoveryEffect as Effect;
    use RecoveryEvent as Event;
    use RecoveryState as State;

    match event {
        Event::Reset => (State::Idle, Vec::new()),
        Event::CommandRefused { message } => {
            let run_id = state.run_id().cloned();
            let effects = vec![Effect::Fail {
                message: message.clone(),
            }];
            (State::Failed { run_id, message }, effects)
        }
        Event::Reconciled { status } => match state {
            State::Connecting { run_id, .. }
            | State::CatchingUp { run_id, .. }
            | State::Live { run_id, .. } => (
                State::Settled { run_id, status },
                vec![Effect::Settle { status }],
            ),
            other => (other, Vec::new()),
        },
        Event::CommandAccepted { run_id, after_seq } => match state {
            State::Idle => {
                let after_seq = AfterSeq::new(after_seq);
                (
                    State::Connecting { run_id, after_seq },
                    vec![Effect::ConnectLive],
                )
            }
            // Duplicate admission (a retried command with the same id) must not
            // restart observation.
            other => (other, Vec::new()),
        },
        Event::StreamConnected {
            connected_seq,
            running,
        } => match state {
            State::Connecting { run_id, after_seq } => {
                let mut cursor = StreamCursor::new(after_seq);
                cursor.observe_connected(connected_seq);
                (
                    State::CatchingUp {
                        run_id,
                        cursor,
                        buffered: Vec::new(),
                        needs_resync: false,
                        running,
                    },
                    vec![Effect::FetchDurable {
                        after_seq: after_seq.get(),
                    }],
                )
            }
            // A duplicate connected frame only updates the watermark.
            State::CatchingUp {
                run_id,
                mut cursor,
                buffered,
                needs_resync,
                running: _,
            } => {
                cursor.observe_connected(connected_seq);
                (
                    State::CatchingUp {
                        run_id,
                        cursor,
                        buffered,
                        needs_resync,
                        running,
                    },
                    Vec::new(),
                )
            }
            State::Live {
                run_id,
                cursor,
                running: _,
            } => (
                State::Live {
                    run_id,
                    cursor,
                    running,
                },
                Vec::new(),
            ),
            other => (other, Vec::new()),
        },
        Event::DurableFrame { seq, terminal } => match state {
            State::CatchingUp {
                run_id,
                cursor,
                buffered,
                needs_resync,
                running,
            } => apply_durable(
                run_id,
                cursor,
                buffered,
                needs_resync,
                running,
                seq,
                terminal,
            ),
            // Replay may start before the connected frame in an in-process
            // test harness. Treat it as an implicit connection.
            State::Connecting { run_id, after_seq } => {
                let cursor = StreamCursor::new(after_seq);
                apply_durable(run_id, cursor, Vec::new(), false, false, seq, terminal)
            }
            // Durable replay is closed at `log.synced`; late durable frames
            // must not double-apply a live event.
            other => (other, Vec::new()),
        },
        Event::LogSynced => match state {
            State::CatchingUp {
                run_id,
                mut cursor,
                buffered,
                needs_resync,
                running,
            } => {
                if needs_resync {
                    return (
                        State::CatchingUp {
                            run_id,
                            cursor,
                            buffered: Vec::new(),
                            needs_resync: false,
                            running,
                        },
                        vec![Effect::FetchDurable {
                            after_seq: cursor.resume_after().get(),
                        }],
                    );
                }
                let mut effects = vec![Effect::ReplayComplete];
                for frame in buffered {
                    if let Some(seq) = frame.seq
                        && !cursor.should_apply(seq)
                    {
                        continue;
                    }
                    effects.push(Effect::ApplyLive { seq: frame.seq });
                    if let Some(seq) = frame.seq {
                        cursor.apply(seq);
                    }
                    if let Some(status) = frame.terminal {
                        effects.push(Effect::Settle { status });
                        return (State::Settled { run_id, status }, effects);
                    }
                }
                if !running {
                    effects.push(Effect::FetchState);
                }
                (
                    State::Live {
                        run_id,
                        cursor,
                        running,
                    },
                    effects,
                )
            }
            other => (other, Vec::new()),
        },
        Event::LiveFrame { seq, terminal } => match state {
            State::CatchingUp {
                run_id,
                cursor,
                mut buffered,
                mut needs_resync,
                running,
            } => {
                // Already replayed from the durable log.
                if let Some(seq) = seq
                    && !cursor.should_apply(seq)
                {
                    if let Some(status) = terminal {
                        return (
                            State::Settled { run_id, status },
                            vec![Effect::Settle { status }],
                        );
                    }
                    return (
                        State::CatchingUp {
                            run_id,
                            cursor,
                            buffered,
                            needs_resync,
                            running,
                        },
                        Vec::new(),
                    );
                }
                let mut effects = Vec::new();
                if buffered.len() >= LIVE_BUFFER_CAP
                    && let Some(index) = buffered.iter().position(|frame| frame.terminal.is_none())
                {
                    let removed = buffered.remove(index);
                    debug_assert!(removed.terminal.is_none());
                    effects.push(Effect::DropBufferedLive { index });
                    needs_resync = true;
                }
                buffered.push(BufferedFrame { seq, terminal });
                effects.push(Effect::BufferLive { seq });
                (
                    State::CatchingUp {
                        run_id,
                        cursor,
                        buffered,
                        needs_resync,
                        running,
                    },
                    effects,
                )
            }
            State::Live {
                run_id,
                cursor,
                running,
            } => {
                if let Some(seq) = seq
                    && !cursor.should_apply(seq)
                {
                    if let Some(status) = terminal {
                        return (
                            State::Settled { run_id, status },
                            vec![Effect::Settle { status }],
                        );
                    }
                    return (
                        State::Live {
                            run_id,
                            cursor,
                            running,
                        },
                        Vec::new(),
                    );
                }
                let mut cursor = cursor;
                let mut effects = vec![Effect::ApplyLive { seq }];
                if let Some(seq) = seq {
                    cursor.apply(seq);
                }
                if let Some(status) = terminal {
                    effects.push(Effect::Settle { status });
                    return (State::Settled { run_id, status }, effects);
                }
                (
                    State::Live {
                        run_id,
                        cursor,
                        running,
                    },
                    effects,
                )
            }
            other => (other, Vec::new()),
        },
        Event::StreamClosed => match state {
            State::Connecting { run_id, after_seq } => (
                State::CatchingUp {
                    run_id,
                    cursor: StreamCursor::new(after_seq),
                    buffered: Vec::new(),
                    needs_resync: false,
                    running: false,
                },
                vec![Effect::FetchDurable {
                    after_seq: after_seq.get(),
                }],
            ),
            State::CatchingUp { run_id, cursor, .. } => (
                State::CatchingUp {
                    run_id,
                    cursor,
                    buffered: Vec::new(),
                    needs_resync: false,
                    running: false,
                },
                vec![Effect::FetchDurable {
                    after_seq: cursor.resume_after().get(),
                }],
            ),
            State::Live { run_id, cursor, .. } => (
                State::CatchingUp {
                    run_id,
                    cursor,
                    buffered: Vec::new(),
                    needs_resync: false,
                    running: false,
                },
                vec![Effect::FetchDurable {
                    after_seq: cursor.resume_after().get(),
                }],
            ),
            other => (other, Vec::new()),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_durable(
    run_id: RunId,
    mut cursor: StreamCursor,
    buffered: Vec<BufferedFrame>,
    needs_resync: bool,
    running: bool,
    seq: DurableSeq,
    terminal: Option<RunStatus>,
) -> (RecoveryState, Vec<RecoveryEffect>) {
    let mut effects = Vec::new();
    if cursor.should_apply(seq) {
        cursor.apply(seq);
        effects.push(RecoveryEffect::ApplyDurable { seq });
    }
    if let Some(status) = terminal {
        effects.push(RecoveryEffect::Settle { status });
        return (RecoveryState::Settled { run_id, status }, effects);
    }
    (
        RecoveryState::CatchingUp {
            run_id,
            cursor,
            buffered,
            needs_resync,
            running,
        },
        effects,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accepted(run: &str, after: u64) -> RecoveryEvent {
        RecoveryEvent::CommandAccepted {
            run_id: RunId::new(run),
            after_seq: after,
        }
    }

    fn connected(seq: u64, running: bool) -> RecoveryEvent {
        RecoveryEvent::StreamConnected {
            connected_seq: seq,
            running,
        }
    }

    fn durable(seq: u64) -> RecoveryEvent {
        RecoveryEvent::DurableFrame {
            seq: DurableSeq::new(seq),
            terminal: None,
        }
    }

    fn live(seq: Option<u64>) -> RecoveryEvent {
        RecoveryEvent::LiveFrame {
            seq: seq.map(DurableSeq::new),
            terminal: None,
        }
    }

    #[test]
    fn recovery_orders_floor_watermark_durable_live_terminal() {
        let mut machine = RunRecoveryMachine::new();
        assert_eq!(
            machine.step(accepted("r1", 5)),
            vec![RecoveryEffect::ConnectLive]
        );
        assert_eq!(
            machine.step(connected(5, true)),
            vec![RecoveryEffect::FetchDurable { after_seq: 5 }]
        );
        assert_eq!(
            machine.step(durable(6)),
            vec![RecoveryEffect::ApplyDurable {
                seq: DurableSeq::new(6)
            }]
        );
        assert_eq!(
            machine.step(durable(7)),
            vec![RecoveryEffect::ApplyDurable {
                seq: DurableSeq::new(7)
            }]
        );
        assert_eq!(
            machine.step(RecoveryEvent::LogSynced),
            vec![RecoveryEffect::ReplayComplete]
        );
        assert_eq!(machine.applied_seq(), Some(DurableSeq::new(7)));
        assert_eq!(
            machine.step(live(Some(8))),
            vec![RecoveryEffect::ApplyLive {
                seq: Some(DurableSeq::new(8))
            }]
        );
        assert_eq!(
            machine.step(RecoveryEvent::LiveFrame {
                seq: None,
                terminal: Some(RunStatus::Complete),
            }),
            vec![
                RecoveryEffect::ApplyLive { seq: None },
                RecoveryEffect::Settle {
                    status: RunStatus::Complete
                }
            ]
        );
        assert!(machine.is_terminal());
    }

    #[test]
    fn live_frames_that_outrun_replay_are_deduped_after_synced() {
        let mut machine = RunRecoveryMachine::new();
        machine.step(accepted("r1", 5));
        machine.step(connected(5, true));
        assert_eq!(
            machine.step(live(Some(6))),
            vec![RecoveryEffect::BufferLive {
                seq: Some(DurableSeq::new(6))
            }]
        );
        assert_eq!(
            machine.step(live(Some(8))),
            vec![RecoveryEffect::BufferLive {
                seq: Some(DurableSeq::new(8))
            }]
        );
        machine.step(durable(6));
        machine.step(durable(7));
        assert_eq!(
            machine.step(RecoveryEvent::LogSynced),
            vec![
                RecoveryEffect::ReplayComplete,
                RecoveryEffect::ApplyLive {
                    seq: Some(DurableSeq::new(8))
                }
            ]
        );
        // Ordinal 7 already came from durable replay; a late live copy is a no-op.
        assert!(machine.step(live(Some(7))).is_empty());
        assert_eq!(machine.applied_seq(), Some(DurableSeq::new(8)));
    }

    #[test]
    fn a_terminal_frame_buffered_during_catch_up_still_settles() {
        let mut machine = RunRecoveryMachine::new();
        machine.step(accepted("r1", 0));
        machine.step(connected(0, true));
        machine.step(RecoveryEvent::LiveFrame {
            seq: None,
            terminal: Some(RunStatus::Aborted),
        });
        assert_eq!(
            machine.step(RecoveryEvent::LogSynced),
            vec![
                RecoveryEffect::ReplayComplete,
                RecoveryEffect::ApplyLive { seq: None },
                RecoveryEffect::Settle {
                    status: RunStatus::Aborted
                }
            ]
        );
        assert!(machine.is_terminal());
    }

    #[test]
    fn a_closed_stream_reconciles_from_the_durable_log() {
        let mut machine = RunRecoveryMachine::new();
        machine.step(accepted("r1", 0));
        machine.step(connected(3, true));
        machine.step(durable(3));
        assert_eq!(
            machine.step(RecoveryEvent::StreamClosed),
            vec![RecoveryEffect::FetchDurable { after_seq: 3 }]
        );
        assert_eq!(
            machine.step(RecoveryEvent::DurableFrame {
                seq: DurableSeq::new(4),
                terminal: Some(RunStatus::Error),
            }),
            vec![
                RecoveryEffect::ApplyDurable {
                    seq: DurableSeq::new(4)
                },
                RecoveryEffect::Settle {
                    status: RunStatus::Error
                }
            ]
        );
        assert!(machine.is_terminal());
    }

    #[test]
    fn a_run_that_finished_before_attach_asks_for_the_final_state() {
        let mut machine = RunRecoveryMachine::new();
        machine.step(accepted("r1", 2));
        machine.step(connected(2, false));
        assert_eq!(
            machine.step(RecoveryEvent::LogSynced),
            vec![RecoveryEffect::ReplayComplete, RecoveryEffect::FetchState]
        );
        assert_eq!(
            machine.step(RecoveryEvent::Reconciled {
                status: RunStatus::Complete
            }),
            vec![RecoveryEffect::Settle {
                status: RunStatus::Complete
            }]
        );
    }

    #[test]
    fn refused_admission_fails_without_connecting() {
        let mut machine = RunRecoveryMachine::new();
        let effects = machine.step(RecoveryEvent::CommandRefused {
            message: "busy".into(),
        });
        assert_eq!(
            effects,
            vec![RecoveryEffect::Fail {
                message: "busy".into()
            }]
        );
        assert!(machine.is_terminal());
    }

    #[test]
    fn buffer_overflow_requests_a_durable_resync_instead_of_dropping_silently() {
        let mut machine = RunRecoveryMachine::new();
        machine.step(accepted("r1", 0));
        machine.step(connected(0, true));
        for _ in 0..LIVE_BUFFER_CAP {
            machine.step(live(None));
        }
        let effects = machine.step(live(None));
        assert!(matches!(
            effects.first(),
            Some(RecoveryEffect::DropBufferedLive { .. })
        ));
        assert_eq!(
            machine.step(RecoveryEvent::LogSynced),
            vec![RecoveryEffect::FetchDurable { after_seq: 0 }]
        );
    }

    #[test]
    fn duplicate_admission_does_not_restart_observation() {
        let mut machine = RunRecoveryMachine::new();
        machine.step(accepted("r1", 0));
        assert!(machine.step(accepted("r1", 0)).is_empty());
        assert_eq!(machine.state().run_id(), Some(&RunId::new("r1")));
    }
}
