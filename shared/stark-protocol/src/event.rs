//! Event wire types: the model-facing delta, the SSE envelope, and the
//! control frames a client folds before applying payloads.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::id::{ChatId, RunId};

/// One model/tool delta. Field order and skip rules are part of the wire
/// contract: recorded streams and live streams must parse identically.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Delta {
    pub kind: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub children: Vec<Value>,
    /// Structured tool metadata (file diffs, code-mode call rows, …).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    /// Out-of-band run state (compaction, context warnings, …). Kept in the
    /// delta stream so every client folds it through the same path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<Value>,
}

impl Delta {
    pub fn text(text: impl Into<String>) -> Self {
        Self::new("text", text)
    }

    pub fn reasoning(text: impl Into<String>) -> Self {
        Self::new("reasoning", text)
    }

    pub fn usage(text: impl Into<String>) -> Self {
        Self::new("usage", text)
    }

    /// A running Code Mode `execute` progress publication: call rows and
    /// file diffs. Mirrors OpenCode's `context.progress` metadata.
    pub fn tool_progress(metadata: Value) -> Self {
        Self::tool_progress_for("execute", metadata)
    }

    /// A progress publication from any tool call (upstream
    /// `Tool.Context.progress`). Each update replaces the call's progress
    /// metadata; the delta carries the tool's effective name.
    pub fn tool_progress_for(tool: impl Into<String>, metadata: Value) -> Self {
        Self {
            kind: "tool_progress".to_string(),
            text: String::new(),
            agent: None,
            model: None,
            ts: None,
            tool: Some(tool.into()),
            args: None,
            ok: None,
            ms: None,
            children: Vec::new(),
            metadata: Some(metadata),
            status: None,
        }
    }

    pub fn end(text: impl Into<String>) -> Self {
        Self::new("end", text)
    }

    pub fn tool_started(tool: impl Into<String>, args: impl Into<String>) -> Self {
        Self {
            kind: "tool_started".to_string(),
            text: String::new(),
            agent: None,
            model: None,
            ts: None,
            tool: Some(tool.into()),
            args: Some(args.into()),
            ok: None,
            ms: None,
            children: Vec::new(),
            metadata: None,
            status: None,
        }
    }

    pub fn tool_finished(
        tool: impl Into<String>,
        args: impl Into<String>,
        ok: bool,
        ms: u64,
        preview: impl Into<String>,
    ) -> Self {
        Self {
            kind: "tool_finished".to_string(),
            text: preview.into(),
            agent: None,
            model: None,
            ts: None,
            tool: Some(tool.into()),
            args: Some(args.into()),
            ok: Some(ok),
            ms: Some(ms),
            children: Vec::new(),
            metadata: None,
            status: None,
        }
    }

    pub fn status(status: Value) -> Self {
        let mut delta = Self::new("status", "");
        delta.status = Some(status);
        delta
    }

    pub fn with_agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = Some(agent.into());
        self
    }

    pub fn with_children(mut self, children: Vec<Value>) -> Self {
        self.children = children;
        self
    }

    pub fn with_metadata(mut self, metadata: Value) -> Self {
        self.metadata = Some(metadata);
        self
    }

    fn new(kind: &str, text: impl Into<String>) -> Self {
        Self {
            kind: kind.to_string(),
            text: text.into(),
            agent: None,
            model: None,
            ts: None,
            tool: None,
            args: None,
            ok: None,
            ms: None,
            children: Vec::new(),
            metadata: None,
            status: None,
        }
    }
}

/// One server-created live event. `id` is an ephemeral `evt_` identity; only a
/// [`crate::event::DurableRef::seq`] may be used as a replay cursor.
#[derive(Debug, Clone)]
pub struct ServerEvent {
    /// Stable event identifier (`evt_...`) carried inside the event envelope.
    /// The legacy SSE endpoints do not emit this field.
    pub id: String,
    /// Unix timestamp in milliseconds when the server created the event.
    pub created: i64,
    pub event: String,
    pub data: Value,
}

impl ServerEvent {
    pub fn new(event: impl Into<String>, data: impl Serialize) -> Self {
        Self {
            id: next_event_id(),
            created: now_ms(),
            event: event.into(),
            data: serde_json::to_value(data).unwrap_or(Value::Null),
        }
    }

    /// The exact data-only envelope used by `/events` and `/log`.
    ///
    /// `{"id":…,"type":…,"created":…,"durable":{…}?,"data":{…}}`
    pub fn envelope(&self) -> EventEnvelope {
        EventEnvelope {
            id: self.id.clone(),
            event: self.event.clone(),
            created: self.created,
            durable: None,
            data: self.data.clone(),
        }
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self.envelope()).unwrap_or(Value::Null)
    }
}

/// Durable metadata attached to replay frames. `seq` is the only replay
/// cursor in the system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableRef {
    #[serde(rename = "aggregateID")]
    pub aggregate_id: String,
    pub seq: u64,
    #[serde(default = "durable_version")]
    pub version: u64,
}

fn durable_version() -> u64 {
    1
}

impl DurableRef {
    pub fn new(aggregate_id: impl Into<String>, seq: u64) -> Self {
        Self {
            aggregate_id: aggregate_id.into(),
            seq,
            version: durable_version(),
        }
    }
}

/// Data-only event envelope shared by live SSE and durable replay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub id: String,
    #[serde(rename = "type")]
    pub event: String,
    pub created: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub durable: Option<DurableRef>,
    pub data: Value,
}

impl EventEnvelope {
    pub fn new(event: impl Into<String>, data: impl Serialize) -> Self {
        ServerEvent::new(event, data).envelope()
    }

    /// The durable cursor carried by this frame, if it is a replay frame.
    pub fn durable_seq(&self) -> Option<u64> {
        self.durable.as_ref().map(|durable| durable.seq)
    }
}

/// Payload of `server.connected`, the first frame on `/events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectedData {
    pub chat_id: ChatId,
    pub running: bool,
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
}

/// Terminal frame `log.synced` marking the end of a durable replay.
///
/// Unlike the event envelope this is a flat object:
/// `{"type":"log.synced","aggregateID":…,"seq":…}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogSynced {
    #[serde(rename = "type")]
    event: String,
    #[serde(rename = "aggregateID")]
    pub aggregate_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
}

impl LogSynced {
    pub fn new(aggregate_id: impl Into<String>, seq: Option<u64>) -> Self {
        Self {
            event: "log.synced".to_string(),
            aggregate_id: aggregate_id.into(),
            seq,
        }
    }

    pub fn event(&self) -> &str {
        &self.event
    }
}

/// Frames that carry no payload and must be classified by `type`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ControlFrame {
    #[serde(rename = "server.connected")]
    Connected(ConnectedData),
    #[serde(rename = "log.synced")]
    LogSynced {
        #[serde(rename = "aggregateID")]
        aggregate_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
    },
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

fn next_event_id() -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(1);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("evt_{:x}{:x}{:x}", now_ms(), std::process::id(), sequence)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_events_have_unique_ids_and_creation_times() {
        let first = ServerEvent::new("delta", serde_json::json!({"kind": "text"}));
        let second = ServerEvent::new("state", serde_json::json!({}));
        assert!(first.id.starts_with("evt_"));
        assert!(second.id.starts_with("evt_"));
        assert_ne!(first.id, second.id);
        assert!(first.created > 0);
        assert!(second.created >= first.created);
    }

    #[test]
    fn envelope_field_order_matches_the_wire() {
        let event = ServerEvent {
            id: "evt_1".into(),
            created: 42,
            event: "delta".into(),
            data: serde_json::json!({"kind": "text"}),
        };
        assert_eq!(
            event.to_value().to_string(),
            r#"{"id":"evt_1","type":"delta","created":42,"data":{"kind":"text"}}"#
        );
    }

    #[test]
    fn durable_envelope_places_metadata_before_data() {
        let envelope = EventEnvelope {
            id: "evt_c_6".into(),
            event: "delta".into(),
            created: 7,
            durable: Some(DurableRef::new("c1", 6)),
            data: serde_json::json!({"kind": "text"}),
        };
        assert_eq!(
            serde_json::to_string(&envelope).unwrap(),
            r#"{"id":"evt_c_6","type":"delta","created":7,"durable":{"aggregateID":"c1","seq":6,"version":1},"data":{"kind":"text"}}"#
        );
    }

    #[test]
    fn log_synced_is_a_flat_control_frame() {
        let frame = LogSynced::new("c1", Some(9));
        assert_eq!(
            serde_json::to_string(&frame).unwrap(),
            r#"{"type":"log.synced","aggregateID":"c1","seq":9}"#
        );
        assert_eq!(frame.event(), "log.synced");
    }

    #[test]
    fn connected_frame_matches_the_handshake() {
        let connected = ConnectedData {
            chat_id: ChatId::new("c1"),
            running: true,
            seq: 5,
            run_id: Some(RunId::new("r1")),
        };
        assert_eq!(
            serde_json::to_string(&connected).unwrap(),
            r#"{"chat_id":"c1","running":true,"seq":5,"run_id":"r1"}"#
        );
        let idle = ConnectedData {
            chat_id: ChatId::new("c1"),
            running: false,
            seq: 0,
            run_id: None,
        };
        assert_eq!(
            serde_json::to_string(&idle).unwrap(),
            r#"{"chat_id":"c1","running":false,"seq":0}"#
        );
    }

    #[test]
    fn control_frame_flattens_the_connected_payload() {
        let frame = ControlFrame::Connected(ConnectedData {
            chat_id: ChatId::new("c1"),
            running: false,
            seq: 3,
            run_id: None,
        });
        assert_eq!(
            serde_json::to_string(&frame).unwrap(),
            r#"{"type":"server.connected","chat_id":"c1","running":false,"seq":3}"#
        );
    }
}
