//! HTTP command and response bodies.
//!
//! These mirror the existing routes byte-for-byte. New fields are additive and
//! optional so an old client keeps working.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::id::{ChatId, CommandId, RunId};

pub fn default_temperature() -> f64 {
    0.7
}

/// How a prompt admitted while a chat is busy is delivered.
///
/// OpenCode's session inbox uses the same split: `Steer` joins the running
/// turn at its next model step; `Queue` waits for the turn (and every steer)
/// to finish. The server steers when a prompt names neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    #[default]
    Steer,
    Queue,
}

impl Delivery {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Steer => "steer",
            Self::Queue => "queue",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "steer" => Some(Self::Steer),
            "queue" => Some(Self::Queue),
            _ => None,
        }
    }
}

/// One durable prompt waiting for a run. The `id` is the eventual
/// `messages.id`, exactly like OpenCode's inbox item id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunInput {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub images: Vec<RunImage>,
}

/// One inline image riding a run input (data URL + display note).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunImage {
    pub url: String,
    #[serde(default)]
    pub note: String,
    /// Declared media MIME for remote references and tool-file payloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// `POST /api/chats/{chat_id}/run` body.
///
/// The chat id lives in the path. `command_id` is the client's idempotency
/// key; a retry with the same id and payload returns the original admission
/// instead of starting a second run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunCommand {
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub model: String,
    #[serde(default = "default_temperature")]
    pub temperature: f64,
    #[serde(default)]
    pub workspace_path: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub chat_id: String,
    #[serde(default)]
    pub attachments: Vec<Value>,
    /// Explicit agent key (built-in or custom). When empty the registry routes
    /// by persisted chat agent, workspace binding, then path/repo rules.
    #[serde(default, alias = "agent_key", skip_serializing_if = "String::is_empty")]
    pub agent: String,
    /// Stable idempotency key. Absent on old clients, which keep the legacy
    /// "one running run per chat" rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_id: Option<CommandId>,
    /// The prompt/message id chosen by the client. It becomes the inbox row
    /// id and the eventual user message id. Old clients omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Set by a client that already knows the chat is busy. Absent keeps the
    /// legacy `409 already_running` refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<Delivery>,
}

impl Default for RunCommand {
    fn default() -> Self {
        Self {
            prompt: String::new(),
            model: String::new(),
            temperature: default_temperature(),
            workspace_path: String::new(),
            workspace_id: String::new(),
            chat_id: String::new(),
            attachments: Vec::new(),
            agent: String::new(),
            command_id: None,
            id: None,
            delivery: None,
        }
    }
}

impl RunCommand {
    /// Deterministic bytes for an idempotency fingerprint. Identical command
    /// retries parse to identical bytes; a changed payload does not.
    pub fn canonical_json(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(self)
    }
}

/// `202 Accepted` response. `after_seq` is the durable floor the client must
/// replay from before applying live frames.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunAccepted {
    pub accepted: bool,
    pub chat_id: ChatId,
    pub run_id: RunId,
    pub after_seq: u64,
    pub route_warning: Option<String>,
    pub agent_hash: String,
    pub agent_changed: bool,
    /// The inbox row id, which is also the eventual user message id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// Echoed only when the command was admitted to the inbox instead of
    /// starting a new run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<Delivery>,
}

/// `409 Conflict` when the chat already has a live run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunConflict {
    pub error: String,
    pub code: ApiErrorCode,
    pub chat_id: ChatId,
    pub run_id: Option<RunId>,
    pub current_seq: u64,
}

impl RunConflict {
    pub fn already_running(
        chat_id: impl Into<ChatId>,
        run_id: Option<RunId>,
        current_seq: u64,
    ) -> Self {
        Self {
            error: "This chat already has a running agent.".to_string(),
            code: ApiErrorCode::AlreadyRunning,
            chat_id: chat_id.into(),
            run_id,
            current_seq,
        }
    }
}

/// Stable machine-readable error codes. Free-form messages stay in `error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiErrorCode {
    AlreadyRunning,
    CommandMismatch,
    Draining,
    Busy,
    BadRequest,
    Unauthorized,
    Forbidden,
    NotFound,
    Conflict,
    Unavailable,
    Internal,
}

/// `{ "error": …, "code": …, …details }`.
///
/// Details are flattened after the stable fields so extra context (running,
/// limit, chat_id, …) keeps its existing position on the wire.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ApiErrorCode>,
    #[serde(flatten, default)]
    pub details: serde_json::Map<String, Value>,
}

impl ApiError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            error: message.into(),
            code: None,
            details: serde_json::Map::new(),
        }
    }

    pub fn with_code(mut self, code: ApiErrorCode) -> Self {
        self.code = Some(code);
        self
    }

    pub fn with_detail(mut self, key: impl Into<String>, value: impl Serialize) -> Self {
        self.details.insert(
            key.into(),
            serde_json::to_value(value).unwrap_or(Value::Null),
        );
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_command_keeps_the_existing_body_shape() {
        let command = RunCommand {
            prompt: "hi".into(),
            model: "Automatic Fallback".into(),
            temperature: 0.7,
            workspace_path: "D:/x".into(),
            workspace_id: "ws-harness".into(),
            ..RunCommand::default()
        };
        let value = serde_json::to_value(&command).unwrap();
        assert_eq!(value["prompt"], "hi");
        assert_eq!(value["temperature"], 0.7);
        assert_eq!(value["attachments"], serde_json::json!([]));
        assert!(value.get("chat_id").is_none());
        assert!(value.get("command_id").is_none());
        assert!(value.get("agent").is_none());
    }

    #[test]
    fn command_id_is_optional_and_transparent() {
        let value = serde_json::json!({"prompt": "hi", "command_id": "cmd-1"});
        let command: RunCommand = serde_json::from_value(value).unwrap();
        assert_eq!(command.command_id, Some(CommandId::new("cmd-1")));
        assert_eq!(command.temperature, 0.7);
    }

    #[test]
    fn accepted_response_matches_the_202_body() {
        let accepted = RunAccepted {
            accepted: true,
            chat_id: ChatId::new("c1"),
            run_id: RunId::new("r1"),
            after_seq: 12,
            route_warning: None,
            agent_hash: "abc".into(),
            agent_changed: false,
            message_id: None,
            delivery: None,
        };
        assert_eq!(
            serde_json::to_string(&accepted).unwrap(),
            r#"{"accepted":true,"chat_id":"c1","run_id":"r1","after_seq":12,"route_warning":null,"agent_hash":"abc","agent_changed":false}"#
        );
    }

    #[test]
    fn conflict_matches_the_409_body() {
        let conflict = RunConflict::already_running("c1", Some(RunId::new("r1")), 4);
        assert_eq!(
            serde_json::to_string(&conflict).unwrap(),
            r#"{"error":"This chat already has a running agent.","code":"already_running","chat_id":"c1","run_id":"r1","current_seq":4}"#
        );
    }

    #[test]
    fn api_error_flattens_details_after_the_stable_fields() {
        let error = ApiError::new("busy")
            .with_code(ApiErrorCode::Busy)
            .with_detail("running", 2)
            .with_detail("limit", 8);
        assert_eq!(
            serde_json::to_string(&error).unwrap(),
            r#"{"error":"busy","code":"busy","running":2,"limit":8}"#
        );
    }
}
