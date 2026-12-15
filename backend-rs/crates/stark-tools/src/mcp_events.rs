//! MCP Events (SEP-3415, beta) client surface — a port of upstream
//! `packages/core/src/mcp/client.ts` events handling and
//! `tool/plugin/mcp-events.ts` (`list_mcp_events` tool).
//! (MIT, OpenCode authors.)
//!
//! Transport notes: rmcp 3.10 negotiates 2026-07-28 and offers
//! `CustomRequest` + subscription routing only internally, so
//! Stark sends `events/list`/`events/stream` as custom requests
//! and receives `notifications/events/*` through
//! `on_custom_notification`, routed by the `_meta` subscription
//! id (the JSON-RPC id of the stream request). Headers mirrored
//! from input schemas (`x-mcp-header`) ride request params'
//! `_meta` — the header-mismatch relist/retry is not ported
//! (documented in mcp.rs header).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};

use crate::mcp::{OpenEventStream, event_streams, pulse_event_stream};

/// Upstream `MISSED_HEARTBEATS * 30s` pre-grant silence bound.
pub const UNGRANTED_SILENCE: Duration = Duration::from_secs(90);
const EVENT_LIST_PAGES: usize = 100;
/// Upstream `REPLAY_LIMIT_MS`: a resumed watch replays at most 1h.
pub const REPLAY_LIMIT_MS: i64 = 60 * 60 * 1000;
/// Upstream rejected stream codes.
const REJECTED_CODES: [i64; 5] = [-32601, -32602, -32023, -32024, -32026];

#[derive(Clone, Debug, PartialEq)]
pub struct EventTypeInfo {
    pub name: String,
    pub description: Option<String>,
    pub delivery: Vec<String>,
    pub input_schema: Value,
    pub payload_schema: Value,
}

impl EventTypeInfo {
    pub fn json(&self) -> Value {
        let mut out = json!({
            "name": self.name,
            "delivery": self.delivery,
            "inputSchema": self.input_schema,
            "payloadSchema": self.payload_schema,
        });
        if let Some(description) = &self.description {
            out["description"] = json!(description);
        }
        out
    }
}

/// One validated event type with its schema matchers (upstream
/// `Known`): arguments/data checks compile the JSON schemas once.
#[derive(Clone)]
struct KnownEvent {
    info: EventTypeInfo,
    arguments: Arc<jsonschema::Validator>,
    data: Arc<jsonschema::Validator>,
}

fn known_events() -> &'static Mutex<HashMap<(String, String), KnownEvent>> {
    static KNOWN: OnceLock<Mutex<HashMap<(String, String), KnownEvent>>> = OnceLock::new();
    KNOWN.get_or_init(|| Mutex::new(HashMap::new()))
}

/// One message on an event stream (upstream `EventMessage`).
#[derive(Clone, Debug, PartialEq)]
pub enum EventMessage {
    Active {
        cursor: Option<String>,
        truncated: bool,
        heartbeat_ms: Option<i64>,
    },
    Event {
        event_id: String,
        name: String,
        timestamp: String,
        data: Value,
        cursor: Option<String>,
    },
    Heartbeat {
        cursor: Option<String>,
    },
    Error {
        code: i64,
        message: String,
        data: Option<Value>,
    },
    Terminated {
        code: i64,
        message: String,
        data: Option<Value>,
    },
}

/// Routes one custom notification into its open stream by
/// subscription id (upstream `streams` map + `heard` pulse).
pub fn route_event_notification(notification: &rmcp::model::CustomNotification) {
    let params = notification.params.clone().unwrap_or(Value::Null);
    let meta = params.get("_meta").cloned().unwrap_or(Value::Null);
    let Some(sub_id) = meta
        .get(crate::mcp::SUBSCRIPTION_ID_KEY)
        .and_then(|value| match value {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
    else {
        return;
    };
    let Some(stream) = event_streams()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&sub_id)
        .cloned()
    else {
        return;
    };
    let message = match notification.method.as_str() {
        "notifications/events/active" => {
            let Some(cursor) = decode_cursor(params.get("cursor")) else {
                return;
            };
            let truncated = params
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let heartbeat_ms = params.get("heartbeatMs").and_then(Value::as_i64);
            // The server's grant is authoritative for silence
            // (upstream `open.silence = heartbeatMs * MISSED_HEARTBEATS`).
            if let Some(ms) = heartbeat_ms.filter(|ms| *ms > 0) {
                *stream.silence.lock().unwrap_or_else(|p| p.into_inner()) =
                    Duration::from_millis((ms * 3) as u64);
            }
            EventMessage::Active {
                cursor,
                truncated,
                heartbeat_ms,
            }
        }
        "notifications/events/event" => {
            let (Some(event_id), Some(name), Some(timestamp), Some(data)) = (
                params.get("eventId").and_then(|value| value.as_str()),
                params.get("name").and_then(|value| value.as_str()),
                params.get("timestamp").and_then(|value| value.as_str()),
                params.get("data"),
            ) else {
                return;
            };
            if !is_iso8601(timestamp) {
                return;
            }
            let Some(cursor) = decode_cursor(params.get("cursor")) else {
                return;
            };
            EventMessage::Event {
                event_id: event_id.to_string(),
                name: name.to_string(),
                timestamp: timestamp.to_string(),
                data: data.clone(),
                cursor,
            }
        }
        "notifications/events/heartbeat" => {
            let Some(cursor) = decode_cursor(params.get("cursor")) else {
                return;
            };
            EventMessage::Heartbeat { cursor }
        }
        "notifications/events/error" => match decode_event_error(&params) {
            Some((code, message, data)) => EventMessage::Error {
                code,
                message,
                data,
            },
            None => return,
        },
        "notifications/events/terminated" => match decode_event_error(&params) {
            Some((code, message, data)) => EventMessage::Terminated {
                code,
                message,
                data,
            },
            None => return,
        },
        _ => return,
    };
    if let EventMessage::Event {
        event_id,
        name,
        timestamp,
        data,
        cursor,
    } = &message
    {
        crate::mcp::emit_mcp_bus(
            "experimental.mcp.event",
            json!({
                "id": sub_id,
                "server": stream.server,
                "name": name,
                "eventId": event_id,
                "timestamp": timestamp,
                "data": data,
                "cursor": cursor,
            }),
        );
    }
    let _ = stream.queue.send(message);
    pulse_event_stream(&sub_id);
}

fn decode_cursor(value: Option<&Value>) -> Option<Option<String>> {
    match value {
        None => Some(None),
        Some(Value::Null) => Some(None),
        Some(Value::String(text)) => Some(Some(text.clone())),
        Some(_) => None,
    }
}

fn decode_event_error(params: &Value) -> Option<(i64, String, Option<Value>)> {
    let error = params.get("error")?;
    Some((
        error.get("code")?.as_i64()?,
        error.get("message")?.as_str()?.to_string(),
        error.get("data").cloned(),
    ))
}

fn is_iso8601(text: &str) -> bool {
    // Upstream pattern: YYYY-MM-DDTHH:MM(:SS(.frac))?(Z|±HH:MM)
    let bytes = text.as_bytes();
    let two = |at: usize, lo: u32, hi: u32| -> bool {
        bytes
            .get(at..at + 2)
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .and_then(|digits| digits.parse::<u32>().ok())
            .is_some_and(|n| (lo..=hi).contains(&n))
    };
    if bytes.len() < 17
        || !bytes[0..4].iter().all(|b| b.is_ascii_digit())
        || bytes[4] != b'-'
        || !two(5, 1, 12)
        || bytes[7] != b'-'
        || !two(8, 1, 31)
        || bytes[10] != b'T'
        || !two(11, 0, 23)
        || bytes[13] != b':'
        || !two(14, 0, 59)
    {
        return false;
    }
    let mut pos = 16;
    if bytes.get(pos) == Some(&b':') {
        if !two(pos + 1, 0, 59) {
            return false;
        }
        pos += 3;
        if bytes.get(pos) == Some(&b'.') {
            pos += 1;
            let start = pos;
            while bytes.get(pos).is_some_and(|b| b.is_ascii_digit()) {
                pos += 1;
            }
            if pos == start {
                return false;
            }
        }
    }
    let tail = &text[pos..];
    tail == "Z"
        || (tail.len() == 6
            && (tail.starts_with('+') || tail.starts_with('-'))
            && tail[3..4].eq(":")
            && tail[1..3].chars().all(|c| c.is_ascii_digit())
            && tail[4..6].chars().all(|c| c.is_ascii_digit()))
}

/// Lists event types for a server (upstream `listEvents`): paginates
/// `events/list`, skips malformed/unusable schemas with warnings.
pub async fn list_event_types(
    manager: &crate::McpManager,
    server_name: &str,
) -> Result<Vec<EventTypeInfo>, String> {
    let mut raw_events: Vec<Value> = Vec::new();
    let mut cursor: Option<String> = None;
    for _page in 0..EVENT_LIST_PAGES {
        let params = match &cursor {
            Some(cursor) => json!({"cursor": cursor}),
            None => json!({}),
        };
        let result = manager
            .with_session(server_name, async |session| {
                custom_request(session, "events/list", params).await
            })
            .await?;
        raw_events.extend(
            result
                .get("events")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        );
        cursor = result
            .get("nextCursor")
            .and_then(|value| value.as_str())
            .map(str::to_string);
        if cursor.is_none() {
            break;
        }
    }
    if cursor.is_some() {
        tracing::warn!(
            "MCP event list for {server_name} has more pages than read ({EVENT_LIST_PAGES})"
        );
    }
    let mut known: HashMap<(String, String), KnownEvent> = HashMap::new();
    let mut out: Vec<EventTypeInfo> = Vec::new();
    for raw in &raw_events {
        let Some(info) = decode_event_type(raw) else {
            tracing::warn!(
                "skipping malformed MCP event type on {server_name}: {}",
                raw.get("name")
                    .and_then(|value| value.as_str())
                    .unwrap_or("?")
            );
            continue;
        };
        let (Ok(arguments), Ok(data)) = (
            jsonschema::validator_for(&info.input_schema),
            jsonschema::validator_for(&info.payload_schema),
        ) else {
            tracing::warn!(
                "skipping MCP event type {} on {server_name} with a schema that can't be checked",
                info.name
            );
            continue;
        };
        known.insert(
            (server_name.to_string(), info.name.clone()),
            KnownEvent {
                info: info.clone(),
                arguments: Arc::new(arguments),
                data: Arc::new(data),
            },
        );
        out.push(info);
    }
    {
        let mut guard = known_events().lock().unwrap_or_else(|p| p.into_inner());
        guard.retain(|(server, _), _| server != server_name);
        guard.extend(known);
    }
    Ok(out)
}

fn decode_event_type(raw: &Value) -> Option<EventTypeInfo> {
    let name = raw.get("name")?.as_str()?.to_string();
    let delivery: Vec<String> = raw
        .get("delivery")?
        .as_array()?
        .iter()
        .filter_map(|value| value.as_str())
        .map(str::to_string)
        .collect();
    if delivery.is_empty() {
        return None;
    }
    let input_schema = raw.get("inputSchema")?.as_object()?;
    let payload_schema = raw.get("payloadSchema")?.as_object()?;
    if input_schema.is_empty() || payload_schema.is_empty() {
        // Upstream requires Record (empty object decodes; matchers
        // still compile) — keep empty objects.
    }
    Some(EventTypeInfo {
        name,
        description: raw
            .get("description")
            .and_then(|value| value.as_str())
            .filter(|text| !text.is_empty())
            .map(str::to_string),
        delivery,
        input_schema: Value::Object(input_schema.clone()),
        payload_schema: Value::Object(payload_schema.clone()),
    })
}

async fn custom_request(
    session: &crate::mcp::RmcpSession,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let request = rmcp::model::ClientRequest::CustomRequest(rmcp::model::CustomRequest::new(
        method.to_string(),
        Some(params),
    ));
    let response = session
        .service
        .send_request(request)
        .await
        .map_err(|error| error.to_string())?;
    match response {
        rmcp::model::ServerResult::CustomResult(result) => Ok(result.0),
        other => Err(format!("unexpected response for {method}: {other:?}")),
    }
}

/// Stream rejection (upstream `EventStreamRejectedError`): typed
/// code + message for automation error mapping.
#[derive(Debug, Clone)]
pub struct EventStreamRejected {
    pub server: String,
    pub code: i64,
    pub message: String,
}

impl std::fmt::Display for EventStreamRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

/// Upstream `check`: relists when unknown, push delivery required,
/// arguments must match the input schema.
pub async fn check_event(
    manager: &crate::McpManager,
    server_name: &str,
    event_name: &str,
    arguments: Option<&Value>,
) -> Result<(), EventStreamRejected> {
    let known = known_events()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&(server_name.to_string(), event_name.to_string()))
        .cloned();
    let known = match known {
        Some(known) => Some(known),
        None => {
            list_event_types(manager, server_name)
                .await
                .map_err(|message| EventStreamRejected {
                    server: server_name.to_string(),
                    code: -32601,
                    message,
                })?;
            known_events()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&(server_name.to_string(), event_name.to_string()))
                .cloned()
        }
    };
    let Some(known) = known else {
        return Err(EventStreamRejected {
            server: server_name.to_string(),
            code: -32023,
            message: format!("No push event type {event_name} on MCP server {server_name}"),
        });
    };
    if !known.info.delivery.iter().any(|mode| mode == "push") {
        return Err(EventStreamRejected {
            server: server_name.to_string(),
            code: -32023,
            message: format!("No push event type {event_name} on MCP server {server_name}"),
        });
    }
    let args = arguments.cloned().unwrap_or(json!({}));
    if !known.arguments.is_valid(&args) {
        return Err(EventStreamRejected {
            server: server_name.to_string(),
            code: -32602,
            message: format!("Arguments for {event_name} do not match its inputSchema"),
        });
    }
    Ok(())
}

/// Opens an `events/stream` (upstream `stream`): returns the
/// receiver end; notifications arrive via `route_event_notification`.
/// The request future runs in a detached task; dropping the
/// receiver cancels it (request cancellation closes the stream).
pub async fn open_event_stream(
    manager: Arc<crate::McpManager>,
    server_name: &str,
    event_name: &str,
    arguments: Option<Value>,
    cursor: Option<String>,
    max_age_ms: Option<i64>,
) -> Result<tokio::sync::mpsc::UnboundedReceiver<EventMessage>, EventStreamRejected> {
    check_event(&manager, server_name, event_name, arguments.as_ref()).await?;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let stream = Arc::new(OpenEventStream {
        queue: tx.clone(),
        heard: Arc::new(std::sync::Mutex::new(None)),
        silence: std::sync::Mutex::new(UNGRANTED_SILENCE),
        server: server_name.to_string(),
    });
    let mut params = json!({"name": event_name});
    if let Some(arguments) = &arguments {
        params["arguments"] = arguments.clone();
    }
    if let Some(cursor) = &cursor {
        params["cursor"] = json!(cursor);
        if max_age_ms.is_none() {
            params["maxAgeMs"] = json!(REPLAY_LIMIT_MS);
        }
    }
    if let Some(max_age) = max_age_ms {
        params["maxAgeMs"] = json!(max_age);
    }
    let server_owned = server_name.to_string();
    let stream_owned = stream.clone();
    tokio::spawn(async move {
        // Silence watcher: heartbeats (or any message) pulse `heard`;
        // three missed intervals without a grant fails the stream.
        let watchdog = {
            let stream = stream_owned.clone();
            let tx = tx.clone();
            let watchdog_server = server_owned.clone();
            tokio::spawn(async move {
                loop {
                    let (waiter_tx, waiter_rx) = tokio::sync::oneshot::channel();
                    {
                        let mut slot = stream.heard.lock().unwrap_or_else(|p| p.into_inner());
                        *slot = Some(waiter_tx);
                    }
                    let silence = *stream.silence.lock().unwrap_or_else(|p| p.into_inner());
                    if tokio::time::timeout(silence, waiter_rx).await.is_err() {
                        let _ = tx.send(EventMessage::Error {
                            code: -32000,
                            message: format!(
                                "MCP server {watchdog_server} stopped sending event stream heartbeats"
                            ),
                            data: None,
                        });
                        return;
                    }
                }
            })
        };
        let call_server = server_owned.clone();
        let call_params = params.clone();
        // Send under the session lock, then release it: the handle
        // owns its response channel, so tool calls on this server
        // are not blocked for the stream's lifetime.
        let handle = manager
            .with_session(&server_owned, async move |session| {
                Ok(send_stream_request(session, &call_server, call_params).await)
            })
            .await
            .map_err(|message| EventStreamRejected {
                server: server_owned.clone(),
                code: -32601,
                message,
            })
            .and_then(|result| result);
        let mut opened_id: Option<String> = None;
        let result = match handle {
            Ok(handle) => {
                let request_id = handle.id.to_string();
                {
                    let mut streams = event_streams().lock().unwrap_or_else(|p| p.into_inner());
                    streams.retain(|_, open| !Arc::ptr_eq(open, &stream_owned));
                    streams.insert(request_id.clone(), stream_owned.clone());
                }
                opened_id = Some(request_id.clone());
                crate::mcp::emit_mcp_bus(
                    "experimental.mcp.subscription.changed",
                    json!({"id": request_id}),
                );
                await_stream_response(handle, &stream_owned, &server_owned).await
            }
            Err(error) => Err(error),
        };
        watchdog.abort();
        event_streams()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|_, open| !Arc::ptr_eq(open, &stream_owned));
        if let Some(id) = opened_id {
            crate::mcp::emit_mcp_bus("experimental.mcp.subscription.changed", json!({"id": id}));
        }
        match result {
            Ok(()) => {}
            Err(error) => {
                let _ = tx.send(EventMessage::Error {
                    code: error.code,
                    message: error.message.clone(),
                    data: None,
                });
            }
        }
    });
    Ok(rx)
}

/// Sends `events/stream` and returns the cancellable handle (rmcp
/// assigns the JSON-RPC id here; notifications carry it back in
/// `_meta.subscriptionId`, which rekeys the stream registry).
async fn send_stream_request(
    session: &crate::mcp::RmcpSession,
    server_name: &str,
    params: Value,
) -> Result<rmcp::service::RequestHandle<rmcp::service::RoleClient>, EventStreamRejected> {
    let request = rmcp::model::ClientRequest::CustomRequest(rmcp::model::CustomRequest::new(
        "events/stream".to_string(),
        Some(params),
    ));
    session
        .service
        .send_cancellable_request(request, Default::default())
        .await
        .map_err(|error| classify_stream_error(server_name, &error))
}

/// Awaits the stream request's completion. Dropping the receiver
/// (queue closed) cancels: the handle drops, which cancels the
/// request upstream-side.
async fn await_stream_response(
    handle: rmcp::service::RequestHandle<rmcp::service::RoleClient>,
    stream: &Arc<OpenEventStream>,
    server: &str,
) -> Result<(), EventStreamRejected> {
    let mut response = Box::pin(handle.await_response());
    loop {
        tokio::select! {
            result = &mut response => {
                return match result {
                    Ok(_) => Ok(()),
                    Err(error) => Err(classify_stream_error(server, &error)),
                };
            }
            _ = tokio::time::sleep(Duration::from_millis(500)) => {
                if stream.queue.is_closed() {
                    return Ok(());
                }
            }
        }
    }
}

fn classify_stream_error(
    server_name: &str,
    error: &rmcp::service::ServiceError,
) -> EventStreamRejected {
    let (code, message) = match error {
        rmcp::service::ServiceError::McpError(data) => {
            (Some(i64::from(data.code.0)), data.message.to_string())
        }
        _ => (None, error.to_string()),
    };
    if let Some(code) = code.filter(|code| REJECTED_CODES.contains(code)) {
        return EventStreamRejected {
            server: server_name.to_string(),
            code,
            message,
        };
    }
    EventStreamRejected {
        server: server_name.to_string(),
        code: -32000,
        message,
    }
}

/// `list_mcp_events` tool (upstream tool/plugin/mcp-events.ts).
/// Dynamic spec pushed while the flag is on (upstream registers it
/// unconditionally; Stark gates the beta extension behind the
/// opt-in `mcp_events` flag).
pub fn list_mcp_events_spec() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "list_mcp_events",
            "description": "List the events an MCP server sends. Use one as an automation's event trigger.",
            "parameters": {
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "MCP server name as configured"}
                },
                "required": ["server"]
            }
        }
    })
}

pub fn push_list_mcp_events_spec(specs: &mut Vec<Value>) {
    if !stark_config::flags::enabled(stark_config::flags::MCP_EVENTS_FLAG) {
        return;
    }
    if !specs
        .iter()
        .any(|spec| spec["function"]["name"] == "list_mcp_events")
    {
        specs.push(list_mcp_events_spec());
    }
}

/// Upstream tool execute body: push-delivery types only, shaped
/// `{server, event, description?, args, data}` for automation
/// triggers. The permission assert (`opencode_list_mcp_events`)
/// rides the caller's tool-approval surface in-core.
pub async fn list_mcp_events_output(
    manager: &crate::McpManager,
    server: &str,
) -> Result<Value, String> {
    if !manager.server_declares_events(server) {
        return Err(format!(
            "MCP server \"{server}\" is not connected or sends no events"
        ));
    }
    let types = list_event_types(manager, server).await?;
    let events: Vec<Value> = types
        .into_iter()
        .filter(|info| info.delivery.iter().any(|mode| mode == "push"))
        .map(|info| {
            let mut entry = json!({
                "server": server,
                "event": info.name,
                "args": info.input_schema,
                "data": info.payload_schema,
            });
            if let Some(description) = info.description {
                entry["description"] = json!(description);
            }
            entry
        })
        .collect();
    Ok(json!({"events": events}))
}

/// Filters stream messages to one event type with schema-valid
/// payloads (upstream stream filter): mismatches are dropped.
pub fn event_matches(manager_server: &str, accepted_name: &str, message: &EventMessage) -> bool {
    match message {
        EventMessage::Event { name, data, .. } => {
            if name != accepted_name {
                tracing::warn!(
                    "dropping an MCP event that doesn't match its event type on {manager_server} ({accepted_name})"
                );
                return false;
            }
            let known = known_events()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&(manager_server.to_string(), accepted_name.to_string()))
                .cloned();
            match known {
                Some(known) => {
                    let ok = known.data.is_valid(data);
                    if !ok {
                        tracing::warn!(
                            "dropping an MCP event that doesn't match its event type on {manager_server} ({accepted_name})"
                        );
                    }
                    ok
                }
                None => true,
            }
        }
        _ => true,
    }
}

/// Where following resumes: last cursor plus the latest delivered
/// event IDs, oldest first (upstream `EventPosition`).
#[derive(Clone, Debug, PartialEq, Default)]
pub struct EventPosition {
    pub cursor: Option<String>,
    pub seen: Vec<String>,
}

impl EventPosition {
    pub fn json(&self) -> Value {
        json!({"cursor": self.cursor, "seen": self.seen})
    }
}

/// One event delivered by a follow (upstream `EventUpdate` event).
#[derive(Clone, Debug, PartialEq)]
pub struct FollowedEvent {
    pub event_id: String,
    pub name: String,
    pub timestamp: String,
    pub data: Value,
    pub cursor: Option<String>,
}

/// What a follow yields (upstream `EventUpdate`).
#[derive(Clone, Debug, PartialEq)]
pub enum FollowUpdate {
    Event {
        event: FollowedEvent,
        position: EventPosition,
        truncated: bool,
    },
    Position {
        position: EventPosition,
    },
    /// Waiting to reopen (disconnected or backing off).
    Pending,
    /// Terminal failure (upstream stream failure): the follow ends
    /// after this update.
    Failed {
        message: String,
    },
}

const SEEN_EVENTS: usize = 100;
const MAX_CURSOR: usize = 4096;

enum FollowStep {
    Yield(FollowUpdate),
    Fail(String),
    Skip,
}

/// One `followEvents` tap step (upstream mcp/index.ts): pure
/// position bookkeeping over a stream message.
fn follow_step(
    server: &str,
    position: &mut EventPosition,
    gap: &mut bool,
    message: &EventMessage,
) -> FollowStep {
    let oversized = |cursor: &Option<String>| -> Option<FollowStep> {
        // A cursor is kept and sent back on every reopen, so a
        // server cannot make it arbitrarily large.
        if cursor.as_ref().is_some_and(|c| c.len() > MAX_CURSOR) {
            Some(FollowStep::Fail(
                "The MCP server sent an oversized event cursor.".to_string(),
            ))
        } else {
            None
        }
    };
    match message {
        EventMessage::Error { code, message, .. } => {
            tracing::warn!("mcp event stream error on {server}: ({code}) {message}");
            FollowStep::Skip
        }
        EventMessage::Terminated { message, .. } => FollowStep::Fail(message.clone()),
        EventMessage::Heartbeat { cursor } => {
            if let Some(step) = oversized(cursor) {
                return step;
            }
            if &position.cursor == cursor {
                FollowStep::Skip
            } else {
                position.cursor = cursor.clone();
                FollowStep::Yield(FollowUpdate::Position {
                    position: position.clone(),
                })
            }
        }
        EventMessage::Active {
            cursor, truncated, ..
        } => {
            if let Some(step) = oversized(cursor) {
                return step;
            }
            *gap |= cursor.is_some() && *truncated;
            position.cursor = cursor.clone();
            FollowStep::Yield(FollowUpdate::Position {
                position: position.clone(),
            })
        }
        EventMessage::Event {
            event_id,
            name,
            timestamp,
            data,
            cursor,
        } => {
            if let Some(step) = oversized(cursor) {
                return step;
            }
            if position.seen.iter().any(|seen| seen == event_id) {
                // Replayed from an older cursor: move only.
                if &position.cursor == cursor {
                    FollowStep::Skip
                } else {
                    position.cursor = cursor.clone();
                    FollowStep::Yield(FollowUpdate::Position {
                        position: position.clone(),
                    })
                }
            } else {
                position.cursor = cursor.clone();
                position.seen.push(event_id.clone());
                if position.seen.len() > SEEN_EVENTS {
                    let excess = position.seen.len() - SEEN_EVENTS;
                    position.seen.drain(..excess);
                }
                let truncated = *gap;
                *gap = false;
                FollowStep::Yield(FollowUpdate::Event {
                    event: FollowedEvent {
                        event_id: event_id.clone(),
                        name: name.clone(),
                        timestamp: timestamp.clone(),
                        data: data.clone(),
                        cursor: cursor.clone(),
                    },
                    position: position.clone(),
                    truncated,
                })
            }
        }
    }
}

/// Upstream `reopen` schedule: exponential from 1s, capped at a
/// 30s spacing, jittered (jitter approximate: sub-second by clock).
fn reopen_delay(attempt: u32) -> Duration {
    let secs = (1u64 << attempt.min(5)).min(30);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64 % 250)
        .unwrap_or(0);
    Duration::from_secs(secs) + Duration::from_millis(nanos)
}

/// Follows an event type (upstream `Mcp.follow` over
/// `followEvents`): reopens broken streams with backoff, skips
/// replayed events, yields positions as the cursor moves. Ends on
/// rejection/termination (terminal `Failed`), server removal of
/// the events offer, or receiver drop / cancel.
#[allow(clippy::too_many_arguments)]
pub fn follow_event_stream(
    manager: Arc<crate::McpManager>,
    server: String,
    name: String,
    arguments: Option<Value>,
    position: EventPosition,
    cancel: tokio_util::sync::CancellationToken,
) -> tokio::sync::mpsc::UnboundedReceiver<FollowUpdate> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut position = position;
        let mut gap = false;
        let mut attempt: u32 = 0;
        'outer: loop {
            if cancel.is_cancelled() {
                break;
            }
            if manager.has_session(&server) && !manager.server_declares_events(&server) {
                let _ = tx.send(FollowUpdate::Failed {
                    message: "The MCP server offers no events.".to_string(),
                });
                break;
            }
            if !manager.has_session(&server) {
                if tx.send(FollowUpdate::Pending).is_err() {
                    break;
                }
                if sleep_or_cancel(reopen_delay(attempt), &cancel).await {
                    break;
                }
                attempt = attempt.saturating_add(1);
                continue;
            }
            let mut stream = match open_event_stream(
                manager.clone(),
                &server,
                &name,
                arguments.clone(),
                position.cursor.clone(),
                None,
            )
            .await
            {
                Ok(stream) => stream,
                Err(rejected) => {
                    if !manager.has_session(&server) {
                        // Disconnected mid-open: wait and retry like
                        // the pending path instead of ending.
                        if tx.send(FollowUpdate::Pending).is_err() {
                            break;
                        }
                        if sleep_or_cancel(reopen_delay(attempt), &cancel).await {
                            break;
                        }
                        attempt = attempt.saturating_add(1);
                        continue;
                    }
                    let _ = tx.send(FollowUpdate::Failed {
                        message: rejected.message,
                    });
                    break;
                }
            };
            let mut activated = false;
            loop {
                let next = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break 'outer,
                    message = stream.recv() => message,
                };
                let Some(message) = next else {
                    break;
                };
                if matches!(message, EventMessage::Active { .. }) {
                    activated = true;
                }
                match follow_step(&server, &mut position, &mut gap, &message) {
                    FollowStep::Yield(update) => {
                        if tx.send(update).is_err() {
                            break 'outer;
                        }
                    }
                    FollowStep::Fail(message) => {
                        let _ = tx.send(FollowUpdate::Failed { message });
                        break 'outer;
                    }
                    FollowStep::Skip => {}
                }
            }
            if tx.send(FollowUpdate::Pending).is_err() {
                break;
            }
            // Only a confirmed open resets the backoff.
            if activated {
                attempt = 0;
            }
            if sleep_or_cancel(reopen_delay(attempt), &cancel).await {
                break;
            }
            attempt = attempt.saturating_add(1);
        }
    });
    rx
}

async fn sleep_or_cancel(delay: Duration, cancel: &tokio_util::sync::CancellationToken) -> bool {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => true,
        _ = tokio::time::sleep(delay) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_cursor_and_event_type() {
        assert_eq!(decode_cursor(None), Some(None));
        assert_eq!(decode_cursor(Some(&Value::Null)), Some(None));
        assert_eq!(
            decode_cursor(Some(&json!("abc"))),
            Some(Some("abc".to_string()))
        );
        assert_eq!(decode_cursor(Some(&json!(3))), None);
        let info = decode_event_type(&json!({
            "name": "push.created",
            "delivery": ["push"],
            "inputSchema": {"type": "object"},
            "payloadSchema": {"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]},
        }))
        .unwrap();
        assert_eq!(info.name, "push.created");
        assert!(decode_event_type(&json!({"name": "x"})).is_none());
        let known = KnownEvent {
            info: info.clone(),
            arguments: Arc::new(jsonschema::validator_for(&info.input_schema).unwrap()),
            data: Arc::new(jsonschema::validator_for(&info.payload_schema).unwrap()),
        };
        assert!(known.data.is_valid(&json!({"id": "1"})));
        assert!(!known.data.is_valid(&json!({"id": 2})));
    }

    #[test]
    fn follow_step_matches_upstream_bookkeeping() {
        let mut position = EventPosition::default();
        let mut gap = false;
        // Heartbeat with same (null) cursor: no yield.
        assert!(matches!(
            follow_step(
                "srv",
                &mut position,
                &mut gap,
                &EventMessage::Heartbeat { cursor: None }
            ),
            FollowStep::Skip
        ));
        // Heartbeat moves cursor: Position yield.
        assert!(matches!(
            follow_step(
                "srv",
                &mut position,
                &mut gap,
                &EventMessage::Heartbeat {
                    cursor: Some("c1".into())
                }
            ),
            FollowStep::Yield(FollowUpdate::Position { .. })
        ));
        // Active truncated with cursor sets gap; always yields.
        assert!(matches!(
            follow_step(
                "srv",
                &mut position,
                &mut gap,
                &EventMessage::Active {
                    cursor: Some("c2".into()),
                    truncated: true,
                    heartbeat_ms: None,
                }
            ),
            FollowStep::Yield(FollowUpdate::Position { .. })
        ));
        assert!(gap);
        // Event carries truncated flag once, then clears.
        match follow_step(
            "srv",
            &mut position,
            &mut gap,
            &EventMessage::Event {
                event_id: "e1".into(),
                name: "push".into(),
                timestamp: "2026-01-01T00:00:00Z".into(),
                data: json!({"id": 1}),
                cursor: Some("c3".into()),
            },
        ) {
            FollowStep::Yield(FollowUpdate::Event {
                truncated,
                position,
                ..
            }) => {
                assert!(truncated);
                assert_eq!(position.cursor.as_deref(), Some("c3"));
                assert_eq!(position.seen, vec!["e1".to_string()]);
            }
            _ => panic!("expected event yield"),
        }
        assert!(!gap);
        // Replay of e1: cursor-only move.
        assert!(matches!(
            follow_step(
                "srv",
                &mut position,
                &mut gap,
                &EventMessage::Event {
                    event_id: "e1".into(),
                    name: "push".into(),
                    timestamp: "2026-01-01T00:00:00Z".into(),
                    data: json!({"id": 1}),
                    cursor: Some("c4".into()),
                }
            ),
            FollowStep::Yield(FollowUpdate::Position { .. })
        ));
        // Oversized cursor is terminal; terminated is terminal;
        // error notifications are logged and skipped.
        assert!(matches!(
            follow_step(
                "srv",
                &mut position,
                &mut gap,
                &EventMessage::Heartbeat {
                    cursor: Some("x".repeat(MAX_CURSOR + 1))
                }
            ),
            FollowStep::Fail(_)
        ));
        assert!(matches!(
            follow_step(
                "srv",
                &mut position,
                &mut gap,
                &EventMessage::Error {
                    code: -1,
                    message: "boom".into(),
                    data: None,
                }
            ),
            FollowStep::Skip
        ));
        assert!(matches!(
            follow_step("srv", &mut position, &mut gap, &EventMessage::Terminated {
                code: -32000,
                message: "ended".into(),
                data: None,
            }),
            FollowStep::Fail(message) if message == "ended"
        ));
    }

    #[test]
    fn iso8601_gate() {
        assert!(is_iso8601("2026-12-13T10:00:00Z"));
        assert!(is_iso8601("2026-12-13T10:00:00.123+02:00"));
        assert!(!is_iso8601("2026-13-01T10:00:00Z"));
        assert!(!is_iso8601("not-a-date"));
    }
}
