//! Backend-facing contract surface.
//!
//! Wire DTOs live in the shared `stark-protocol` crate so the desktop client
//! and the backend compile against one definition. This crate keeps the
//! model-facing tool-spec validation, which is backend-only.
//!
//! The re-exports below preserve the old `stark_contract::{Delta, AppState, …}`
//! paths for one migration phase; new code should import `stark_protocol`.

pub mod model_tool;
pub mod tool;

pub use stark_protocol::event::{Delta, ServerEvent};
pub use stark_protocol::state::{AppState, PlanItem, TokenUsage};
pub use stark_protocol::{Delivery, RunAccepted, RunCommand, RunConflict, RunImage, RunInput};
pub use tool::{ToolSpec, ToolSpecError, ToolSpecFile, ToolSpecLoadError};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_paths_still_expose_the_wire_types() {
        assert_eq!(Delta::text("hi").kind, "text");
        assert_eq!(AppState::default().selected_temp, 0.7);
        let event = ServerEvent::new("delta", serde_json::json!({"kind": "text"}));
        assert!(event.id.starts_with("evt_"));
    }
}
