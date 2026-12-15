//! Wire contract shared by the Stark backend and desktop clients.
//!
//! This crate is dependency-light on purpose: serde, JSON, and `thiserror`
//! only. It must never depend on the backend runtime, the desktop UI, or Rune.
//! Keeping it standalone is what lets `stark-contract`, the native client and
//! the wasm client compile against exactly one set of wire types.

pub mod api;
pub mod canvas;
pub mod cursor;
pub mod event;
pub mod id;
pub mod recovery;
pub mod state;

pub use api::{
    ApiError, ApiErrorCode, Delivery, RunAccepted, RunCommand, RunConflict, RunImage, RunInput,
};
pub use canvas::{
    CANVAS_SCHEMA_VERSION, CanvasAddon, CanvasChat, CanvasDocument, CanvasItem, CanvasItemId,
    CanvasProject,
};
pub use cursor::{AfterSeq, DurableSeq, StreamCursor};
pub use event::{
    ConnectedData, ControlFrame, Delta, DurableRef, EventEnvelope, LogSynced, ServerEvent,
};
pub use id::{AgentKey, ChatId, CommandId, EventId, ProjectId, RunId, ThreadId, WorkspaceId};
pub use recovery::{
    BufferedFrame, LIVE_BUFFER_CAP, RecoveryEffect, RecoveryEvent, RecoveryState,
    RunRecoveryMachine, RunStatus,
};
pub use state::{AppState, PlanItem, TokenUsage};
