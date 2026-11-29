//! Stark orchestration services.
//!
//! This crate is the seam between transport (`stark-server`) and the agent
//! runtime (`stark-core`). It owns admission, the live-run registry and the
//! durable command ledger. Transport code calls it; it never calls HTTP.
//!
//! The remaining services (`DurableAgentSupervisor`, `GroupRunner`,
//! `ScheduleDispatcher`, `DurableOutbox`) move here in follow-up steps; the
//! module boundary exists so they have one place to land.

pub mod ledger;
pub mod runs;
pub mod supervisor;

pub use ledger::{
    AdmissionReceipt, CommandLedger, CommandLookup, CommandState, FileCommandLedger, LedgerError,
    MAX_COMMAND_RECORDS, MemoryCommandLedger, PendingCommand,
};
pub use runs::{
    ClaimError, CommandClaim, DEFAULT_MAX_RUNS, MAX_RUNS_ENV, RunAttachment, RunClaim, RunManager,
};
pub use supervisor::{RunStatus, RunSupervisor, RunTerminal};
