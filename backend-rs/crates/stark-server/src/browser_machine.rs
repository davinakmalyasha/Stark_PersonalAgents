#![allow(dead_code)] // Full upstream transition surface; tests and future tools exercise variants not wired yet.

//! Browser connection/request state machine — port of upstream
//! `packages/plugin-browser/src/machine.ts` (MIT, OpenCode authors).
//!
//! Pure transitions over `ConnectionState`: attachment lifecycle
//! (`attaching` -> `attached` -> `revoking`), permission sync
//! serialization, pending browser commands, request settlement/
//! timeout/cancel effects, tab selection, and disposal.

use std::collections::BTreeMap;

use serde_json::{Value, json};

/// How long one permission sync may take (upstream
/// `PERMISSION_SYNC_TIMEOUT_MS`).
pub const PERMISSION_SYNC_TIMEOUT_MS: u64 = 10_000;
/// How long a dispatched browser command may run before timeout and
/// cancellation (upstream `REQUEST_TIMEOUT_MS`).
pub const REQUEST_TIMEOUT_MS: u64 = 60_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionSync {
    pub attempt: u64,
    pub allow: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SessionState {
    Attaching {
        attempt: u64,
        connection_id: String,
        sync: PermissionSync,
    },
    Attached {
        attempt: u64,
        connection_id: String,
        browser_state: Value,
        /// Pending commands in insertion order (`requestID` -> command).
        pending: Vec<(String, Value)>,
    },
    Revoking {
        sync: PermissionSync,
        deleted: bool,
    },
}

impl SessionState {
    pub fn connection_id(&self) -> Option<&str> {
        match self {
            SessionState::Attaching { connection_id, .. }
            | SessionState::Attached { connection_id, .. } => Some(connection_id),
            SessionState::Revoking { .. } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ConnectionState {
    Active {
        next_attempt: u64,
        sessions: BTreeMap<String, SessionState>,
    },
    Disposed {
        next_attempt: u64,
        sessions: BTreeMap<String, SessionState>,
    },
}

impl ConnectionState {
    pub fn next_attempt(&self) -> u64 {
        match self {
            ConnectionState::Active { next_attempt, .. }
            | ConnectionState::Disposed { next_attempt, .. } => *next_attempt,
        }
    }

    pub fn sessions(&self) -> &BTreeMap<String, SessionState> {
        match self {
            ConnectionState::Active { sessions, .. }
            | ConnectionState::Disposed { sessions, .. } => sessions,
        }
    }
}

pub fn create_connection_state() -> ConnectionState {
    ConnectionState::Active {
        next_attempt: 1,
        sessions: BTreeMap::new(),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum SessionEvent {
    AttachStarted {
        session_id: String,
        attempt: u64,
        connection_id: String,
    },
    AttachClosed {
        session_id: String,
        attempt: u64,
    },
    PermissionsSynced {
        session_id: String,
        attempt: u64,
    },
    PermissionsFailed {
        session_id: String,
        attempt: u64,
        error: Value,
    },
    PermissionsTimedOut {
        session_id: String,
        attempt: u64,
    },
    StateUpdated {
        session_id: String,
        connection_id: String,
        browser_state: Value,
    },
    RequestStarted {
        session_id: String,
        connection_id: String,
        request_id: String,
        command: Value,
    },
    RequestDispatchFailed {
        session_id: String,
        connection_id: String,
        request_id: String,
        error: Value,
    },
    RequestSettled {
        session_id: String,
        connection_id: String,
        request_id: String,
        outcome: Value,
    },
    RequestTimedOut {
        session_id: String,
        connection_id: String,
        request_id: String,
    },
    RequestCancelled {
        session_id: String,
        connection_id: String,
        request_id: String,
    },
    SessionMoved {
        session_id: String,
    },
    SessionDeleted {
        session_id: String,
    },
    Disposed,
}

impl SessionEvent {
    pub fn session_id(&self) -> &str {
        match self {
            SessionEvent::Disposed => "",
            SessionEvent::AttachStarted { session_id, .. }
            | SessionEvent::AttachClosed { session_id, .. }
            | SessionEvent::PermissionsSynced { session_id, .. }
            | SessionEvent::PermissionsFailed { session_id, .. }
            | SessionEvent::PermissionsTimedOut { session_id, .. }
            | SessionEvent::StateUpdated { session_id, .. }
            | SessionEvent::RequestStarted { session_id, .. }
            | SessionEvent::RequestDispatchFailed { session_id, .. }
            | SessionEvent::RequestSettled { session_id, .. }
            | SessionEvent::RequestTimedOut { session_id, .. }
            | SessionEvent::RequestCancelled { session_id, .. }
            | SessionEvent::SessionMoved { session_id }
            | SessionEvent::SessionDeleted { session_id } => session_id,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachmentOutcome {
    Closed,
    Replaced,
    Unavailable,
}

impl AttachmentOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            AttachmentOutcome::Closed => "closed",
            AttachmentOutcome::Replaced => "replaced",
            AttachmentOutcome::Unavailable => "unavailable",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SettlementError {
    pub message: String,
    pub metadata: Option<Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RequestSettlement {
    Ok(Value),
    Err(SettlementError),
}

#[derive(Clone, Debug, PartialEq)]
pub enum ConnectionEffect {
    SyncPermissions {
        session_id: String,
        attempt: u64,
        allow: bool,
    },
    CloseAttachment {
        attempt: u64,
        outcome: AttachmentOutcome,
    },
    EmitControl {
        control: Value,
    },
    DispatchCommand {
        session_id: String,
        connection_id: String,
        request_id: String,
    },
    SettleRequest {
        request_id: String,
        settlement: RequestSettlement,
    },
    Warn {
        message: String,
        error: Option<Value>,
    },
    NotifyDrained,
}

pub struct ConnectionTransition {
    pub state: ConnectionState,
    pub effects: Vec<ConnectionEffect>,
}

pub fn transition_connection(state: ConnectionState, event: SessionEvent) -> ConnectionTransition {
    if matches!(event, SessionEvent::Disposed) {
        return dispose(state);
    }
    // A request whose attachment closed or was replaced after the
    // tool picked it was never sent.
    if let SessionEvent::RequestStarted {
        session_id,
        connection_id,
        request_id,
        ..
    } = &event
        && !is_attached_connection(&state, session_id, connection_id)
    {
        return ConnectionTransition {
            state,
            effects: vec![ConnectionEffect::SettleRequest {
                request_id: request_id.clone(),
                settlement: RequestSettlement::Err(disconnected_before_dispatch()),
            }],
        };
    }
    let session_id = event.session_id().to_string();
    let entry = state.sessions().get(&session_id).cloned();
    if let ConnectionState::Disposed { .. } = &state {
        let Some(SessionState::Revoking { sync, deleted }) = entry else {
            return ConnectionTransition {
                state,
                effects: Vec::new(),
            };
        };
        let revoking = SessionState::Revoking { sync, deleted };
        let step = transition_revoking(&revoking, &event, state.next_attempt());
        let Some(step) = step else {
            return ConnectionTransition {
                state,
                effects: Vec::new(),
            };
        };
        let mut sessions = state.sessions().clone();
        match step.entry {
            Some(entry) => {
                sessions.insert(session_id, entry);
            }
            None => {
                sessions.remove(&session_id);
            }
        }
        let mut effects = step.effects;
        if sessions.is_empty() {
            effects.push(ConnectionEffect::NotifyDrained);
        }
        return ConnectionTransition {
            state: ConnectionState::Disposed {
                next_attempt: step.next_attempt,
                sessions,
            },
            effects,
        };
    }
    let step = transition_session(entry, &event, state.next_attempt());
    let Some(step) = step else {
        return ConnectionTransition {
            state,
            effects: Vec::new(),
        };
    };
    let mut sessions = state.sessions().clone();
    match step.entry {
        Some(entry) => {
            sessions.insert(session_id, entry);
        }
        None => {
            sessions.remove(&session_id);
        }
    }
    ConnectionTransition {
        state: ConnectionState::Active {
            next_attempt: step.next_attempt,
            sessions,
        },
        effects: step.effects,
    }
}

pub fn dispose(state: ConnectionState) -> ConnectionTransition {
    let ConnectionState::Active {
        next_attempt,
        sessions,
    } = state
    else {
        return ConnectionTransition {
            state,
            effects: Vec::new(),
        };
    };
    let mut effects = Vec::new();
    let mut revoking = BTreeMap::new();
    let mut next = next_attempt;
    for (session_id, entry) in sessions {
        match entry {
            SessionState::Revoking { sync, deleted } => {
                revoking.insert(session_id, SessionState::Revoking { sync, deleted });
            }
            SessionState::Attaching { attempt, sync, .. } => {
                revoking.insert(
                    session_id,
                    SessionState::Revoking {
                        sync,
                        deleted: false,
                    },
                );
                effects.push(ConnectionEffect::CloseAttachment {
                    attempt,
                    outcome: AttachmentOutcome::Closed,
                });
            }
            SessionState::Attached {
                attempt,
                connection_id,
                browser_state,
                pending,
            } => {
                let step = revoke_attached(
                    SessionState::Attached {
                        attempt,
                        connection_id,
                        browser_state,
                        pending,
                    },
                    &session_id,
                    next,
                );
                next = step.next_attempt;
                if let Some(entry) = step.entry {
                    revoking.insert(session_id, entry);
                }
                effects.extend(step.effects);
            }
        }
    }
    if revoking.is_empty() {
        effects.push(ConnectionEffect::NotifyDrained);
    }
    ConnectionTransition {
        state: ConnectionState::Disposed {
            next_attempt: next,
            sessions: revoking,
        },
        effects,
    }
}

struct Step {
    entry: Option<SessionState>,
    next_attempt: u64,
    effects: Vec<ConnectionEffect>,
}

fn transition_session(
    entry: Option<SessionState>,
    event: &SessionEvent,
    next_attempt: u64,
) -> Option<Step> {
    if let SessionEvent::AttachStarted {
        session_id,
        attempt,
        connection_id,
    } = event
    {
        return attach(entry, session_id, *attempt, connection_id, next_attempt);
    }
    let entry = entry?;
    match entry {
        SessionState::Revoking { sync, deleted } => transition_revoking(
            &SessionState::Revoking { sync, deleted },
            event,
            next_attempt,
        ),
        SessionState::Attaching {
            attempt,
            connection_id,
            sync,
        } => transition_attaching(
            &SessionState::Attaching {
                attempt,
                connection_id,
                sync,
            },
            event,
            next_attempt,
        ),
        SessionState::Attached {
            attempt,
            connection_id,
            browser_state,
            pending,
        } => transition_attached(
            &SessionState::Attached {
                attempt,
                connection_id,
                browser_state,
                pending,
            },
            event,
            next_attempt,
        ),
    }
}

fn attach(
    entry: Option<SessionState>,
    session_id: &str,
    attempt: u64,
    connection_id: &str,
    next_attempt: u64,
) -> Option<Step> {
    if attempt != next_attempt {
        return None;
    }
    let attaching = |sync: PermissionSync| SessionState::Attaching {
        attempt,
        connection_id: connection_id.to_string(),
        sync,
    };
    if let Some(SessionState::Attaching {
        attempt: previous,
        sync,
        ..
    }) = &entry
    {
        return Some(Step {
            entry: Some(attaching(sync.clone())),
            next_attempt: next_attempt + 1,
            effects: vec![ConnectionEffect::CloseAttachment {
                attempt: *previous,
                outcome: AttachmentOutcome::Replaced,
            }],
        });
    }
    if let Some(SessionState::Revoking { sync, .. }) = &entry {
        return Some(Step {
            entry: Some(attaching(sync.clone())),
            next_attempt: next_attempt + 1,
            effects: Vec::new(),
        });
    }
    let sync = PermissionSync {
        attempt: next_attempt + 1,
        allow: true,
    };
    let mut effects = Vec::new();
    if let Some(SessionState::Attached {
        attempt: previous,
        connection_id: previous_connection,
        browser_state,
        pending,
    }) = entry
    {
        effects.extend(fail_pending(&SessionState::Attached {
            attempt: previous,
            connection_id: previous_connection,
            browser_state,
            pending,
        }));
        effects.push(ConnectionEffect::CloseAttachment {
            attempt: previous,
            outcome: AttachmentOutcome::Replaced,
        });
    }
    effects.push(ConnectionEffect::SyncPermissions {
        session_id: session_id.to_string(),
        attempt: sync.attempt,
        allow: sync.allow,
    });
    Some(Step {
        entry: Some(attaching(sync)),
        next_attempt: next_attempt + 2,
        effects,
    })
}

fn sync_warning(event: &SessionEvent, sync: &PermissionSync) -> Vec<ConnectionEffect> {
    let action = if sync.allow { "grant" } else { "revoke" };
    match event {
        SessionEvent::PermissionsFailed { error, .. } => vec![ConnectionEffect::Warn {
            message: format!("Browser permission {action} failed"),
            error: Some(error.clone()),
        }],
        SessionEvent::PermissionsTimedOut { .. } => vec![ConnectionEffect::Warn {
            message: format!(
                "Browser permission {action} timed out after {PERMISSION_SYNC_TIMEOUT_MS} ms"
            ),
            error: None,
        }],
        _ => Vec::new(),
    }
}

fn transition_attaching(
    entry: &SessionState,
    event: &SessionEvent,
    next_attempt: u64,
) -> Option<Step> {
    let SessionState::Attaching {
        attempt,
        connection_id,
        sync,
    } = entry
    else {
        return None;
    };
    let sync_event = matches!(
        event,
        SessionEvent::PermissionsSynced { .. }
            | SessionEvent::PermissionsFailed { .. }
            | SessionEvent::PermissionsTimedOut { .. }
    );
    if sync_event {
        let event_attempt = match event {
            SessionEvent::PermissionsSynced { attempt, .. }
            | SessionEvent::PermissionsFailed { attempt, .. }
            | SessionEvent::PermissionsTimedOut { attempt, .. } => *attempt,
            _ => 0,
        };
        if event_attempt != sync.attempt {
            return None;
        }
        let warning = sync_warning(event, sync);
        if !sync.allow {
            let next_sync = PermissionSync {
                attempt: next_attempt,
                allow: true,
            };
            let mut effects = warning;
            effects.push(ConnectionEffect::SyncPermissions {
                session_id: event.session_id().to_string(),
                attempt: next_sync.attempt,
                allow: next_sync.allow,
            });
            return Some(Step {
                entry: Some(SessionState::Attaching {
                    attempt: *attempt,
                    connection_id: connection_id.clone(),
                    sync: next_sync,
                }),
                next_attempt: next_attempt + 1,
                effects,
            });
        }
        if matches!(event, SessionEvent::PermissionsSynced { .. }) {
            return Some(Step {
                entry: Some(SessionState::Attached {
                    attempt: *attempt,
                    connection_id: connection_id.clone(),
                    browser_state: json!({"tabs": [], "focusedTabID": null}),
                    pending: Vec::new(),
                }),
                next_attempt,
                effects: vec![ConnectionEffect::EmitControl {
                    control: json!({
                        "type": "attached",
                        "connectionID": connection_id,
                        "version": 4,
                    }),
                }],
            });
        }
        let next_sync = PermissionSync {
            attempt: next_attempt,
            allow: false,
        };
        let mut effects = warning;
        effects.push(ConnectionEffect::CloseAttachment {
            attempt: *attempt,
            outcome: AttachmentOutcome::Unavailable,
        });
        effects.push(ConnectionEffect::SyncPermissions {
            session_id: event.session_id().to_string(),
            attempt: next_sync.attempt,
            allow: next_sync.allow,
        });
        return Some(Step {
            entry: Some(SessionState::Revoking {
                sync: next_sync,
                deleted: false,
            }),
            next_attempt: next_attempt + 1,
            effects,
        });
    }
    let closed = matches!(event, SessionEvent::AttachClosed { attempt: event_attempt, .. } if event_attempt == attempt)
        || matches!(
            event,
            SessionEvent::SessionMoved { .. } | SessionEvent::SessionDeleted { .. }
        );
    if closed {
        let deleted = matches!(event, SessionEvent::SessionDeleted { .. });
        return Some(Step {
            entry: Some(SessionState::Revoking {
                sync: sync.clone(),
                deleted,
            }),
            next_attempt,
            effects: vec![ConnectionEffect::CloseAttachment {
                attempt: *attempt,
                outcome: AttachmentOutcome::Closed,
            }],
        });
    }
    None
}

fn transition_attached(
    entry: &SessionState,
    event: &SessionEvent,
    next_attempt: u64,
) -> Option<Step> {
    let SessionState::Attached {
        attempt,
        connection_id,
        browser_state,
        pending,
    } = entry
    else {
        return None;
    };
    match event {
        SessionEvent::StateUpdated {
            connection_id: event_connection,
            browser_state: event_state,
            ..
        } => {
            if connection_id != event_connection || browser_state == event_state {
                return None;
            }
            Some(Step {
                entry: Some(SessionState::Attached {
                    attempt: *attempt,
                    connection_id: connection_id.clone(),
                    browser_state: event_state.clone(),
                    pending: pending.clone(),
                }),
                next_attempt,
                effects: Vec::new(),
            })
        }
        SessionEvent::RequestStarted {
            connection_id: event_connection,
            request_id,
            command,
            ..
        } => {
            if connection_id != event_connection || pending.iter().any(|(id, _)| id == request_id) {
                return None;
            }
            let mut next_pending = pending.clone();
            next_pending.push((request_id.clone(), command.clone()));
            Some(Step {
                entry: Some(SessionState::Attached {
                    attempt: *attempt,
                    connection_id: connection_id.clone(),
                    browser_state: browser_state.clone(),
                    pending: next_pending,
                }),
                next_attempt,
                effects: vec![ConnectionEffect::DispatchCommand {
                    session_id: event.session_id().to_string(),
                    connection_id: connection_id.clone(),
                    request_id: request_id.clone(),
                }],
            })
        }
        SessionEvent::RequestDispatchFailed { .. }
        | SessionEvent::RequestSettled { .. }
        | SessionEvent::RequestTimedOut { .. }
        | SessionEvent::RequestCancelled { .. } => {
            let (event_connection, request_id, kind) = match event {
                SessionEvent::RequestDispatchFailed {
                    connection_id,
                    request_id,
                    error,
                    ..
                } => (
                    connection_id,
                    request_id,
                    SettleKind::DispatchFailed(error.clone()),
                ),
                SessionEvent::RequestSettled {
                    connection_id,
                    request_id,
                    outcome,
                    ..
                } => (
                    connection_id,
                    request_id,
                    SettleKind::Settled(outcome.clone()),
                ),
                SessionEvent::RequestTimedOut {
                    connection_id,
                    request_id,
                    ..
                } => (connection_id, request_id, SettleKind::TimedOut),
                SessionEvent::RequestCancelled {
                    connection_id,
                    request_id,
                    ..
                } => (connection_id, request_id, SettleKind::Cancelled),
                _ => return None,
            };
            if connection_id != event_connection {
                return None;
            }
            let command = pending
                .iter()
                .find(|(id, _)| id == request_id)
                .map(|(_, command)| command.clone())?;
            let next_pending: Vec<(String, Value)> = pending
                .iter()
                .filter(|(id, _)| id != request_id)
                .cloned()
                .collect();
            let attached_entry = SessionState::Attached {
                attempt: *attempt,
                connection_id: connection_id.clone(),
                browser_state: browser_state.clone(),
                pending: next_pending,
            };
            let effects = settle_request(&attached_entry, request_id, kind, &command);
            Some(Step {
                entry: Some(attached_entry),
                next_attempt,
                effects,
            })
        }
        SessionEvent::SessionDeleted { .. } => {
            let attached_entry = SessionState::Attached {
                attempt: *attempt,
                connection_id: connection_id.clone(),
                browser_state: browser_state.clone(),
                pending: pending.clone(),
            };
            let mut effects = fail_pending(&attached_entry);
            effects.push(ConnectionEffect::CloseAttachment {
                attempt: *attempt,
                outcome: AttachmentOutcome::Closed,
            });
            Some(Step {
                entry: None,
                next_attempt,
                effects,
            })
        }
        SessionEvent::AttachClosed {
            attempt: event_attempt,
            ..
        } if event_attempt == attempt => {
            let attached_entry = SessionState::Attached {
                attempt: *attempt,
                connection_id: connection_id.clone(),
                browser_state: browser_state.clone(),
                pending: pending.clone(),
            };
            Some(revoke_attached(
                attached_entry,
                event.session_id(),
                next_attempt,
            ))
        }
        SessionEvent::SessionMoved { .. } => {
            let attached_entry = SessionState::Attached {
                attempt: *attempt,
                connection_id: connection_id.clone(),
                browser_state: browser_state.clone(),
                pending: pending.clone(),
            };
            Some(revoke_attached(
                attached_entry,
                event.session_id(),
                next_attempt,
            ))
        }
        _ => None,
    }
}

enum SettleKind {
    DispatchFailed(Value),
    Settled(Value),
    TimedOut,
    Cancelled,
}

fn settle_request(
    entry: &SessionState,
    request_id: &str,
    kind: SettleKind,
    command: &Value,
) -> Vec<ConnectionEffect> {
    let SessionState::Attached { connection_id, .. } = entry else {
        return Vec::new();
    };
    let action_type = command
        .get("action")
        .and_then(|action| action.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let cancel = ConnectionEffect::EmitControl {
        control: json!({
            "type": "cancel",
            "connectionID": connection_id,
            "requestID": request_id,
        }),
    };
    let settle = |settlement: RequestSettlement| ConnectionEffect::SettleRequest {
        request_id: request_id.to_string(),
        settlement,
    };
    match kind {
        SettleKind::Cancelled => vec![cancel],
        SettleKind::TimedOut => vec![
            settle(RequestSettlement::Err(timed_out(action_type))),
            cancel,
        ],
        SettleKind::DispatchFailed(_error) => {
            let message = format!(
                "Could not dispatch browser.{action_type}. Check the desktop connection and call browser.tabs.list({{}}) before deciding whether to retry."
            );
            vec![settle(RequestSettlement::Err(SettlementError {
                message,
                metadata: None,
            }))]
        }
        SettleKind::Settled(outcome) => {
            if outcome.get("type").and_then(Value::as_str) == Some("success") {
                let result = outcome.get("result").cloned().unwrap_or(Value::Null);
                vec![settle(RequestSettlement::Ok(result))]
            } else {
                let code = outcome
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let message = outcome.get("message").and_then(Value::as_str).unwrap_or("");
                vec![settle(RequestSettlement::Err(SettlementError {
                    message: format!("[browser.{code}] {message}"),
                    metadata: Some(json!({"code": code})),
                }))]
            }
        }
    }
}

fn transition_revoking(
    entry: &SessionState,
    event: &SessionEvent,
    next_attempt: u64,
) -> Option<Step> {
    let SessionState::Revoking { sync, deleted } = entry else {
        return None;
    };
    if matches!(event, SessionEvent::SessionDeleted { .. }) {
        return if *deleted {
            None
        } else {
            Some(Step {
                entry: Some(SessionState::Revoking {
                    sync: sync.clone(),
                    deleted: true,
                }),
                next_attempt,
                effects: Vec::new(),
            })
        };
    }
    let sync_event = matches!(
        event,
        SessionEvent::PermissionsSynced { .. }
            | SessionEvent::PermissionsFailed { .. }
            | SessionEvent::PermissionsTimedOut { .. }
    );
    if !sync_event {
        return None;
    }
    let event_attempt = match event {
        SessionEvent::PermissionsSynced { attempt, .. }
        | SessionEvent::PermissionsFailed { attempt, .. }
        | SessionEvent::PermissionsTimedOut { attempt, .. } => *attempt,
        _ => 0,
    };
    if event_attempt != sync.attempt {
        return None;
    }
    let warning = sync_warning(event, sync);
    if sync.allow && !*deleted {
        let next_sync = PermissionSync {
            attempt: next_attempt,
            allow: false,
        };
        let mut effects = warning;
        effects.push(ConnectionEffect::SyncPermissions {
            session_id: event.session_id().to_string(),
            attempt: next_sync.attempt,
            allow: next_sync.allow,
        });
        return Some(Step {
            entry: Some(SessionState::Revoking {
                sync: next_sync,
                deleted: false,
            }),
            next_attempt: next_attempt + 1,
            effects,
        });
    }
    Some(Step {
        entry: None,
        next_attempt,
        effects: warning,
    })
}

fn revoke_attached(entry: SessionState, session_id: &str, next_attempt: u64) -> Step {
    let SessionState::Attached { attempt, .. } = &entry else {
        return Step {
            entry: None,
            next_attempt,
            effects: Vec::new(),
        };
    };
    let sync = PermissionSync {
        attempt: next_attempt,
        allow: false,
    };
    let mut effects = fail_pending(&entry);
    effects.push(ConnectionEffect::CloseAttachment {
        attempt: *attempt,
        outcome: AttachmentOutcome::Closed,
    });
    effects.push(ConnectionEffect::SyncPermissions {
        session_id: session_id.to_string(),
        attempt: sync.attempt,
        allow: sync.allow,
    });
    Step {
        entry: Some(SessionState::Revoking {
            sync,
            deleted: false,
        }),
        next_attempt: next_attempt + 1,
        effects,
    }
}

fn fail_pending(entry: &SessionState) -> Vec<ConnectionEffect> {
    let SessionState::Attached { pending, .. } = entry else {
        return Vec::new();
    };
    pending
        .iter()
        .map(|(request_id, _)| ConnectionEffect::SettleRequest {
            request_id: request_id.clone(),
            settlement: RequestSettlement::Err(disconnected_after_dispatch()),
        })
        .collect()
}

pub fn disconnected_before_dispatch() -> SettlementError {
    SettlementError {
        message: "[browser.disconnected] The desktop app disconnected before this action was sent; no action ran. Call browser.tabs.list({}) to check whether it has reconnected before you try again.".to_string(),
        metadata: None,
    }
}

pub fn disconnected_after_dispatch() -> SettlementError {
    SettlementError {
        message: "[browser.disconnected] The desktop app disconnected while this action ran; the action may already have run. Once browser.tabs.list({}) succeeds again, inspect the tab with browser.snapshot({tabID}) before you repeat a click, submission, upload, or evaluation.".to_string(),
        metadata: None,
    }
}

pub fn timed_out(action_type: &str) -> SettlementError {
    SettlementError {
        message: format!(
            "[browser.timeout] browser.{action_type} did not finish within {} seconds; its outcome is unknown. Check the desktop connection, call browser.tabs.list({{}}), and inspect the tab or browser.files.list({{tabID}}) for completed work. Do not blindly repeat a mutating action or start another recording.",
            REQUEST_TIMEOUT_MS / 1000
        ),
        metadata: None,
    }
}

pub fn is_connection_disposed(state: &ConnectionState) -> bool {
    matches!(state, ConnectionState::Disposed { .. })
}

pub fn has_session(state: &ConnectionState, session_id: &str) -> bool {
    state.sessions().contains_key(session_id)
}

pub fn select_next_attempt(state: &ConnectionState) -> u64 {
    state.next_attempt()
}

pub fn select_attachment(
    state: &ConnectionState,
    session_id: &str,
    connection_id: &str,
) -> Option<u64> {
    if is_connection_disposed(state) {
        return None;
    }
    match state.sessions().get(session_id)? {
        SessionState::Attaching {
            attempt,
            connection_id: entry_connection,
            ..
        }
        | SessionState::Attached {
            attempt,
            connection_id: entry_connection,
            ..
        } if entry_connection == connection_id => Some(*attempt),
        _ => None,
    }
}

pub fn is_attached_connection(
    state: &ConnectionState,
    session_id: &str,
    connection_id: &str,
) -> bool {
    if is_connection_disposed(state) {
        return false;
    }
    matches!(
        state.sessions().get(session_id),
        Some(SessionState::Attached {
            connection_id: entry_connection,
            ..
        }) if entry_connection == connection_id
    )
}

pub fn select_pending_command(
    state: &ConnectionState,
    session_id: &str,
    connection_id: &str,
    request_id: &str,
) -> Option<Value> {
    if is_connection_disposed(state) {
        return None;
    }
    match state.sessions().get(session_id)? {
        SessionState::Attached {
            connection_id: entry_connection,
            pending,
            ..
        } if entry_connection == connection_id => pending
            .iter()
            .find(|(id, _)| id == request_id)
            .map(|(_, command)| command.clone()),
        _ => None,
    }
}

pub struct ConnectionSelection {
    pub connection_id: String,
    pub tabs: Vec<Value>,
}

pub fn select_connection(
    state: &ConnectionState,
    session_id: &str,
) -> Result<ConnectionSelection, String> {
    let entry = match state {
        ConnectionState::Active { sessions, .. } => sessions.get(session_id),
        ConnectionState::Disposed { .. } => None,
    };
    let Some(entry) = entry else {
        return Err("No browser is attached to this session. It attaches when the session is open in the OpenCode desktop app. No action ran. Continue without the browser; retry only after it attaches.".to_string());
    };
    match entry {
        SessionState::Revoking { .. } => Err("No browser is attached to this session. It attaches when the session is open in the OpenCode desktop app. No action ran. Continue without the browser; retry only after it attaches.".to_string()),
        SessionState::Attaching { .. } => Err("The desktop browser is still connecting to this session. No action ran. Retry only after it attaches.".to_string()),
        SessionState::Attached {
            connection_id,
            browser_state,
            ..
        } => Ok(ConnectionSelection {
            connection_id: connection_id.clone(),
            tabs: browser_state
                .get("tabs")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        }),
    }
}

pub struct TargetSelection {
    pub connection_id: String,
    pub tab: Option<Value>,
}

pub fn select_target(
    state: &ConnectionState,
    session_id: &str,
    action: &Value,
) -> Result<TargetSelection, String> {
    let connection = select_connection(state, session_id)?;
    let tab_id = action.get("tabID").and_then(Value::as_str);
    let tab = tab_id.and_then(|tab_id| {
        connection
            .tabs
            .iter()
            .find(|tab| tab.get("id").and_then(Value::as_str) == Some(tab_id))
            .cloned()
    });
    if let Some(tab_id) = tab_id
        && tab.is_none()
    {
        return Err(tab_unavailable(tab_id, &connection.tabs));
    }
    Ok(TargetSelection {
        connection_id: connection.connection_id,
        tab,
    })
}

fn tab_unavailable(tab_id: &str, tabs: &[Value]) -> String {
    let listed: Vec<String> = tabs
        .iter()
        .take(10)
        .map(|tab| {
            let id = tab.get("id").and_then(Value::as_str).unwrap_or("");
            let url = tab.get("url").and_then(Value::as_str).unwrap_or("");
            if url.chars().count() > 100 {
                let short: String = url.chars().take(100).collect();
                format!("{id} ({short}…)")
            } else {
                format!("{id} ({url})")
            }
        })
        .collect();
    let more = if tabs.len() > listed.len() {
        format!(
            ", and {} more from browser.tabs.list({{}})",
            tabs.len() - listed.len()
        )
    } else {
        String::new()
    };
    let body = if listed.is_empty() {
        "This session has no open tabs. Open one with browser.tabs.open({ url })".to_string()
    } else {
        format!(
            "Open tabs: {}{more}. Use one of these IDs",
            listed.join(", ")
        )
    };
    format!(
        "[browser.tab_unavailable] No open tab in this session has the ID {tab_id}; it was closed or came from another session. {body}. Never use a request ID, file ID, or element ref as a tabID."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "ses_browser";
    const OTHER: &str = "ses_other";

    fn tab_id() -> String {
        "tab_1".to_string()
    }

    fn tab() -> Value {
        json!({
            "id": tab_id(),
            "url": "https://example.com/",
            "title": "Example",
            "loading": false,
            "canGoBack": false,
            "canGoForward": false,
            "generation": 1,
        })
    }

    fn command() -> Value {
        json!({"action": {"type": "tabs.list"}, "files": []})
    }

    fn success_outcome() -> Value {
        json!({"type": "success", "result": {"value": {"ok": true}, "files": []}})
    }

    fn failure_outcome() -> Value {
        json!({"type": "failure", "code": "navigation", "message": "Blocked"})
    }

    fn run(state: ConnectionState, events: Vec<SessionEvent>) -> ConnectionState {
        events.into_iter().fold(state, |state, event| {
            transition_connection(state, event).state
        })
    }

    fn run_effects(
        state: &ConnectionState,
        events: Vec<SessionEvent>,
    ) -> (ConnectionState, Vec<ConnectionEffect>) {
        let mut effects = Vec::new();
        let state = events.into_iter().fold(state.clone(), |state, event| {
            let transition = transition_connection(state, event);
            effects.extend(transition.effects);
            transition.state
        });
        (state, effects)
    }

    fn attach_event(
        state: &ConnectionState,
        connection_id: &str,
        session_id: &str,
    ) -> SessionEvent {
        SessionEvent::AttachStarted {
            session_id: session_id.to_string(),
            attempt: select_next_attempt(state),
            connection_id: connection_id.to_string(),
        }
    }

    fn synced(attempt: u64, session_id: &str) -> SessionEvent {
        SessionEvent::PermissionsSynced {
            session_id: session_id.to_string(),
            attempt,
        }
    }

    fn syncs(effects: &[ConnectionEffect]) -> Vec<&ConnectionEffect> {
        effects
            .iter()
            .filter(|effect| matches!(effect, ConnectionEffect::SyncPermissions { .. }))
            .collect()
    }

    fn last_sync(effects: &[ConnectionEffect]) -> (String, u64, bool) {
        match syncs(effects).last().expect("expected a permission sync") {
            ConnectionEffect::SyncPermissions {
                session_id,
                attempt,
                allow,
            } => (session_id.clone(), *attempt, *allow),
            _ => unreachable!(),
        }
    }

    fn checks(effects: &[ConnectionEffect]) -> Vec<(u64, AttachmentOutcome)> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                ConnectionEffect::CloseAttachment { attempt, outcome } => {
                    Some((*attempt, *outcome))
                }
                _ => None,
            })
            .collect()
    }

    fn controls(effects: &[ConnectionEffect]) -> Vec<Value> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                ConnectionEffect::EmitControl { control } => Some(control.clone()),
                _ => None,
            })
            .collect()
    }

    fn settlements(effects: &[ConnectionEffect]) -> Vec<(String, RequestSettlement)> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                ConnectionEffect::SettleRequest {
                    request_id,
                    settlement,
                } => Some((request_id.clone(), settlement.clone())),
                _ => None,
            })
            .collect()
    }

    fn attached() -> ConnectionState {
        let initial = create_connection_state();
        let started = attach_event(&initial, "conn_1", SESSION);
        let (state, effects) = run_effects(&initial, vec![started]);
        let (_, attempt, allow) = last_sync(&effects);
        assert!(allow);
        run(state, vec![synced(attempt, SESSION)])
    }

    fn started(request_id: &str, connection_id: &str) -> SessionEvent {
        SessionEvent::RequestStarted {
            session_id: SESSION.to_string(),
            connection_id: connection_id.to_string(),
            request_id: request_id.to_string(),
            command: command(),
        }
    }

    #[test]
    fn attachment_replace_never_revokes_replacement_grant() {
        let first = attached();
        let (state, effects) =
            run_effects(&first, vec![attach_event(&attached(), "conn_2", SESSION)]);
        assert!(checks(&effects).contains(&(1, AttachmentOutcome::Replaced)));
        assert!(matches!(
            state.sessions().get(SESSION),
            Some(SessionState::Attaching { connection_id, .. }) if connection_id == "conn_2"
        ));
        let closed = SessionEvent::AttachClosed {
            session_id: SESSION.to_string(),
            attempt: 1,
        };
        let transition = transition_connection(state.clone(), closed);
        assert_eq!(transition.state, state);
        assert!(transition.effects.is_empty());
        let (_, grant, allow) = last_sync(&effects);
        assert!(allow);
        let (state, effects) = run_effects(&state, vec![synced(grant, SESSION)]);
        assert_eq!(
            controls(&effects),
            vec![json!({"type": "attached", "connectionID": "conn_2", "version": 4})]
        );
        assert!(is_attached_connection(&state, SESSION, "conn_2"));
        assert!(syncs(&effects).is_empty());
    }

    #[test]
    fn reattach_waits_for_revoke_in_flight_then_grants() {
        let state = attached();
        let closed = SessionEvent::AttachClosed {
            session_id: SESSION.to_string(),
            attempt: 1,
        };
        let (state, effects) = run_effects(&state, vec![closed]);
        let (_, revoke, allow) = last_sync(&effects);
        assert!(!allow);
        let (state, effects) = run_effects(&state, vec![attach_event(&state, "conn_2", SESSION)]);
        assert!(effects.is_empty());
        assert!(matches!(
            state.sessions().get(SESSION),
            Some(SessionState::Attaching { connection_id, sync, .. })
                if connection_id == "conn_2" && !sync.allow && sync.attempt == revoke
        ));
        let (state, effects) = run_effects(&state, vec![synced(revoke, SESSION)]);
        let (_, grant, allow) = last_sync(&effects);
        assert!(allow);
        assert!(controls(&effects).is_empty());
        let (state, effects) = run_effects(&state, vec![synced(grant, SESSION)]);
        assert_eq!(
            controls(&effects),
            vec![json!({"type": "attached", "connectionID": "conn_2", "version": 4})]
        );
        assert!(is_attached_connection(&state, SESSION, "conn_2"));
    }

    #[test]
    fn replace_while_attaching_reuses_grant_in_flight() {
        let initial = create_connection_state();
        let (state, effects) =
            run_effects(&initial, vec![attach_event(&initial, "conn_1", SESSION)]);
        let (_, grant, _) = last_sync(&effects);
        let (state, effects) = run_effects(&state, vec![attach_event(&state, "conn_2", SESSION)]);
        assert_eq!(checks(&effects), vec![(1, AttachmentOutcome::Replaced)]);
        let (_, effects) = run_effects(&state, vec![synced(grant, SESSION)]);
        assert_eq!(
            controls(&effects),
            vec![json!({"type": "attached", "connectionID": "conn_2", "version": 4})]
        );
    }

    #[test]
    fn handshake_hides_attachments_until_grant_succeeds() {
        let initial = create_connection_state();
        let (state, effects) = run_effects(
            &initial,
            vec![attach_event(&create_connection_state(), "conn_1", SESSION)],
        );
        assert!(controls(&effects).is_empty());
        let err = select_connection(&state, SESSION).err().unwrap();
        assert!(err.contains("still connecting"), "{err}");
        let (after, effects) = run_effects(&state, vec![started("req_1", "conn_1")]);
        assert_eq!(after, state);
        let settled = settlements(&effects);
        assert_eq!(settled[0].0, "req_1");
        match &settled[0].1 {
            RequestSettlement::Err(error) => assert!(error.message.contains("no action ran")),
            other => panic!("unexpected settlement {other:?}"),
        }
        let updated = SessionEvent::StateUpdated {
            session_id: SESSION.to_string(),
            connection_id: "conn_1".to_string(),
            browser_state: json!({"tabs": [tab()], "focusedTabID": tab_id()}),
        };
        let (after, effects) = run_effects(&state, vec![updated]);
        assert_eq!(after, state);
        assert!(effects.is_empty());
        let (_, grant, _) = last_sync(&effects_of_initial_attach());
        let (state, effects) = run_effects(&state, vec![synced(grant, SESSION)]);
        assert_eq!(
            controls(&effects),
            vec![json!({"type": "attached", "connectionID": "conn_1", "version": 4})]
        );
        assert!(select_target(&state, SESSION, &json!({"type": "tabs.list"})).is_ok());
    }

    fn effects_of_initial_attach() -> Vec<ConnectionEffect> {
        let initial = create_connection_state();
        run_effects(
            &initial,
            vec![attach_event(&create_connection_state(), "conn_1", SESSION)],
        )
        .1
    }

    #[test]
    fn attach_closed_or_moved_while_attaching_never_sends_attached() {
        for case in ["closed", "moved"] {
            let initial = create_connection_state();
            let (state, effects) = run_effects(
                &initial,
                vec![attach_event(&create_connection_state(), "conn_1", SESSION)],
            );
            let (_, grant, _) = last_sync(&effects);
            let event = if case == "closed" {
                SessionEvent::AttachClosed {
                    session_id: SESSION.to_string(),
                    attempt: 1,
                }
            } else {
                SessionEvent::SessionMoved {
                    session_id: SESSION.to_string(),
                }
            };
            let (state, effects) = run_effects(&state, vec![event]);
            assert_eq!(checks(&effects), vec![(1, AttachmentOutcome::Closed)]);
            let (state, effects) = run_effects(&state, vec![synced(grant, SESSION)]);
            assert!(controls(&effects).is_empty());
            let (_, revoke, allow) = last_sync(&effects);
            assert!(!allow);
            let (state, effects) = run_effects(&state, vec![synced(revoke, SESSION)]);
            assert!(effects.is_empty());
            assert!(state.sessions().get(SESSION).is_none());
        }
    }

    #[test]
    fn request_for_replaced_connection_is_never_sent() {
        let state = attached();
        let (state, effects) =
            run_effects(&state, vec![attach_event(&attached(), "conn_2", SESSION)]);
        let (_, grant, _) = last_sync(&effects);
        let state = run(state, vec![synced(grant, SESSION)]);
        let (after, effects) = run_effects(&state, vec![started("req_1", "conn_1")]);
        assert_eq!(after, state);
        assert_eq!(effects.len(), 1);
        match &settlements(&effects)[0].1 {
            RequestSettlement::Err(error) => assert!(error.message.contains("no action ran")),
            other => panic!("unexpected settlement {other:?}"),
        }
    }

    #[test]
    fn grant_failure_or_timeout_fails_attach_and_revokes() {
        for failed in ["failed", "timed_out"] {
            let initial = create_connection_state();
            let (state, effects) = run_effects(
                &initial,
                vec![attach_event(&create_connection_state(), "conn_1", SESSION)],
            );
            let (_, grant, _) = last_sync(&effects);
            let event = if failed == "failed" {
                SessionEvent::PermissionsFailed {
                    session_id: SESSION.to_string(),
                    attempt: grant,
                    error: json!("session gone"),
                }
            } else {
                SessionEvent::PermissionsTimedOut {
                    session_id: SESSION.to_string(),
                    attempt: grant,
                }
            };
            let (state, effects) = run_effects(&state, vec![event]);
            assert!(checks(&effects).contains(&(1, AttachmentOutcome::Unavailable)));
            assert!(
                effects
                    .iter()
                    .any(|effect| matches!(effect, ConnectionEffect::Warn { .. }))
            );
            assert!(controls(&effects).is_empty());
            let (_, revoke, allow) = last_sync(&effects);
            assert!(!allow);
            let next = if failed == "failed" {
                SessionEvent::PermissionsFailed {
                    session_id: SESSION.to_string(),
                    attempt: revoke,
                    error: Value::Null,
                }
            } else {
                SessionEvent::PermissionsTimedOut {
                    session_id: SESSION.to_string(),
                    attempt: revoke,
                }
            };
            let (state, effects) = run_effects(&state, vec![next]);
            assert!(state.sessions().get(SESSION).is_none());
            assert!(syncs(&effects).is_empty());
        }
    }

    #[test]
    fn failed_revoke_before_reattach_still_grants() {
        let state = attached();
        let (state, effects) = run_effects(
            &state,
            vec![SessionEvent::AttachClosed {
                session_id: SESSION.to_string(),
                attempt: 1,
            }],
        );
        let (_, revoke, _) = last_sync(&effects);
        let event = attach_event(&state, "conn_2", SESSION);
        let (state, _) = run_effects(&state, vec![event]);
        let (state, effects) = run_effects(
            &state,
            vec![SessionEvent::PermissionsTimedOut {
                session_id: SESSION.to_string(),
                attempt: revoke,
            }],
        );
        let (_, _, allow) = last_sync(&effects);
        assert!(allow);
        assert!(matches!(
            state.sessions().get(SESSION),
            Some(SessionState::Attaching { connection_id, .. }) if connection_id == "conn_2"
        ));
    }

    #[test]
    fn stale_sync_and_attach_events_change_nothing() {
        let initial = create_connection_state();
        let (first_state, effects) = run_effects(
            &initial,
            vec![attach_event(&create_connection_state(), "conn_1", SESSION)],
        );
        let (_, grant, _) = last_sync(&effects);
        for event in [
            synced(99, SESSION),
            SessionEvent::PermissionsFailed {
                session_id: SESSION.to_string(),
                attempt: 99,
                error: Value::Null,
            },
            SessionEvent::PermissionsTimedOut {
                session_id: SESSION.to_string(),
                attempt: 99,
            },
            synced(grant, OTHER),
            SessionEvent::AttachClosed {
                session_id: SESSION.to_string(),
                attempt: 99,
            },
            SessionEvent::AttachStarted {
                session_id: SESSION.to_string(),
                attempt: 1,
                connection_id: "conn_9".to_string(),
            },
        ] {
            let transition = transition_connection(first_state.clone(), event);
            assert_eq!(transition.state, first_state);
            assert!(transition.effects.is_empty());
        }
        assert_eq!(initial.sessions().len(), 0);
    }

    #[test]
    fn requests_dispatch_once_and_settle_matching_results() {
        let state = attached();
        let (state, effects) = run_effects(&state, vec![started("req_1", "conn_1")]);
        assert_eq!(
            effects,
            vec![ConnectionEffect::DispatchCommand {
                session_id: SESSION.to_string(),
                connection_id: "conn_1".to_string(),
                request_id: "req_1".to_string(),
            }]
        );
        assert_eq!(
            select_pending_command(&state, SESSION, "conn_1", "req_1"),
            Some(command())
        );
        assert_eq!(
            select_pending_command(&state, SESSION, "conn_2", "req_1"),
            None
        );
        for (outcome, expected_ok, message_contains) in [
            (success_outcome(), true, ""),
            (failure_outcome(), false, "[browser.navigation] Blocked"),
        ] {
            let live = run(attached(), vec![started("req_1", "conn_1")]);
            let (next, effects) = run_effects(
                &live,
                vec![SessionEvent::RequestSettled {
                    session_id: SESSION.to_string(),
                    connection_id: "conn_1".to_string(),
                    request_id: "req_1".to_string(),
                    outcome,
                }],
            );
            let (request_id, settlement) = &settlements(&effects)[0];
            assert_eq!(request_id, "req_1");
            match settlement {
                RequestSettlement::Ok(result) => {
                    assert!(expected_ok);
                    assert_eq!(result["value"]["ok"], true);
                }
                RequestSettlement::Err(error) => {
                    assert!(!expected_ok);
                    assert!(
                        error.message.contains(message_contains),
                        "{}",
                        error.message
                    );
                    assert_eq!(error.metadata.as_ref().unwrap()["code"], "navigation");
                }
            }
            assert!(select_pending_command(&next, SESSION, "conn_1", "req_1").is_none());
        }
    }

    #[test]
    fn dispatch_failure_timeout_and_cancel_effects() {
        let live = run(attached(), vec![started("req_1", "conn_1")]);
        let (_, effects) = run_effects(
            &live,
            vec![SessionEvent::RequestDispatchFailed {
                session_id: SESSION.to_string(),
                connection_id: "conn_1".to_string(),
                request_id: "req_1".to_string(),
                error: json!("bus closed"),
            }],
        );
        assert!(controls(&effects).is_empty());
        match &settlements(&effects)[0].1 {
            RequestSettlement::Err(error) => {
                assert!(
                    error
                        .message
                        .contains("Could not dispatch browser.tabs.list")
                )
            }
            other => panic!("unexpected {other:?}"),
        }
        let (_, effects) = run_effects(
            &live,
            vec![SessionEvent::RequestTimedOut {
                session_id: SESSION.to_string(),
                connection_id: "conn_1".to_string(),
                request_id: "req_1".to_string(),
            }],
        );
        match &settlements(&effects)[0].1 {
            RequestSettlement::Err(error) => assert!(error.message.contains("[browser.timeout]")),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            controls(&effects),
            vec![json!({"type": "cancel", "connectionID": "conn_1", "requestID": "req_1"})]
        );
        let (_, effects) = run_effects(
            &live,
            vec![SessionEvent::RequestCancelled {
                session_id: SESSION.to_string(),
                connection_id: "conn_1".to_string(),
                request_id: "req_1".to_string(),
            }],
        );
        assert_eq!(
            effects,
            vec![ConnectionEffect::EmitControl {
                control: json!({"type": "cancel", "connectionID": "conn_1", "requestID": "req_1"})
            }]
        );
    }

    #[test]
    fn close_fails_pending_as_possibly_run_and_late_results_do_nothing() {
        let live = run(attached(), vec![started("req_1", "conn_1")]);
        let (_, effects) = run_effects(
            &live,
            vec![SessionEvent::AttachClosed {
                session_id: SESSION.to_string(),
                attempt: 1,
            }],
        );
        assert!(controls(&effects).is_empty());
        match &settlements(&effects)[0].1 {
            RequestSettlement::Err(error) => {
                assert!(error.message.contains("the action may already have run"))
            }
            other => panic!("unexpected {other:?}"),
        }
        let settled = run(
            run(attached(), vec![started("req_1", "conn_1")]),
            vec![SessionEvent::RequestSettled {
                session_id: SESSION.to_string(),
                connection_id: "conn_1".to_string(),
                request_id: "req_1".to_string(),
                outcome: success_outcome(),
            }],
        );
        for event in [
            SessionEvent::RequestSettled {
                session_id: SESSION.to_string(),
                connection_id: "conn_1".to_string(),
                request_id: "req_1".to_string(),
                outcome: success_outcome(),
            },
            SessionEvent::RequestTimedOut {
                session_id: SESSION.to_string(),
                connection_id: "conn_1".to_string(),
                request_id: "req_1".to_string(),
            },
            SessionEvent::RequestCancelled {
                session_id: SESSION.to_string(),
                connection_id: "conn_1".to_string(),
                request_id: "req_1".to_string(),
            },
            SessionEvent::RequestDispatchFailed {
                session_id: SESSION.to_string(),
                connection_id: "conn_1".to_string(),
                request_id: "req_1".to_string(),
                error: Value::Null,
            },
        ] {
            let transition = transition_connection(settled.clone(), event);
            assert_eq!(transition.state, settled);
            assert!(transition.effects.is_empty());
        }
    }

    #[test]
    fn browser_state_resolves_targets_for_matching_connection_only() {
        let state = attached();
        let browser_state = json!({"tabs": [tab()], "focusedTabID": tab_id()});
        let stale = transition_connection(
            state.clone(),
            SessionEvent::StateUpdated {
                session_id: SESSION.to_string(),
                connection_id: "conn_2".to_string(),
                browser_state: browser_state.clone(),
            },
        );
        assert_eq!(stale.state, state);
        assert!(
            select_target(&state, SESSION, &json!({"type": "back", "tabID": tab_id()}))
                .err()
                .unwrap()
                .contains("[browser.tab_unavailable]")
        );
        let next = run(
            state,
            vec![SessionEvent::StateUpdated {
                session_id: SESSION.to_string(),
                connection_id: "conn_1".to_string(),
                browser_state,
            }],
        );
        let selected = select_target(&next, SESSION, &json!({"type": "back", "tabID": tab_id()}))
            .expect("tab resolves");
        assert_eq!(selected.connection_id, "conn_1");
        assert_eq!(selected.tab.unwrap()["id"], tab_id());
        let closed = format!("tab_{}", uuid::Uuid::new_v4());
        let error = select_target(&next, SESSION, &json!({"type": "reload", "tabID": closed}))
            .err()
            .unwrap();
        assert!(error.contains(&format!(
            "[browser.tab_unavailable] No open tab in this session has the ID {closed}; it was closed or came from another session. Open tabs: {} (https://example.com/). Use one of these IDs. Never use a request ID, file ID, or element ref as a tabID.",
            tab_id()
        )), "{error}");
        // Empty session target message.
        let empty = run(
            next,
            vec![SessionEvent::StateUpdated {
                session_id: SESSION.to_string(),
                connection_id: "conn_1".to_string(),
                browser_state: json!({"tabs": [], "focusedTabID": null}),
            }],
        );
        let error = select_target(
            &empty,
            SESSION,
            &json!({"type": "reload", "tabID": tab_id()}),
        )
        .err()
        .unwrap();
        assert!(
            error.contains(
                "This session has no open tabs. Open one with browser.tabs.open({ url })"
            ),
            "{error}"
        );
        // More than ten tabs truncates the listing.
        let many: Vec<Value> = (0..12)
            .map(|i| {
                let mut value = tab();
                value["id"] = json!(format!("tab_{i}"));
                value
            })
            .collect();
        let many_state = run(
            attached(),
            vec![SessionEvent::StateUpdated {
                session_id: SESSION.to_string(),
                connection_id: "conn_1".to_string(),
                browser_state: json!({"tabs": many, "focusedTabID": null}),
            }],
        );
        let error = select_target(
            &many_state,
            SESSION,
            &json!({"type": "reload", "tabID": "missing"}),
        )
        .err()
        .unwrap();
        assert!(
            error.contains("and 2 more from browser.tabs.list({})"),
            "{error}"
        );
        assert!(!error.contains("tab_10"));
    }

    #[test]
    fn deletion_and_move_lifecycles() {
        let deleted = run(
            attached(),
            vec![SessionEvent::SessionDeleted {
                session_id: SESSION.to_string(),
            }],
        );
        assert!(deleted.sessions().get(SESSION).is_none());

        let (state, effects) = run_effects(
            &attached(),
            vec![SessionEvent::SessionDeleted {
                session_id: SESSION.to_string(),
            }],
        );
        assert!(state.sessions().get(SESSION).is_none());
        assert!(checks(&effects).contains(&(1, AttachmentOutcome::Closed)));
        assert!(syncs(&effects).is_empty());

        let (state, effects) = run_effects(
            &attached(),
            vec![SessionEvent::SessionMoved {
                session_id: SESSION.to_string(),
            }],
        );
        assert!(checks(&effects).contains(&(1, AttachmentOutcome::Closed)));
        let (_, _, allow) = last_sync(&effects);
        assert!(!allow);
        assert!(matches!(
            state.sessions().get(SESSION),
            Some(SessionState::Revoking { .. })
        ));

        let initial = create_connection_state();
        let (state, effects) = run_effects(
            &initial,
            vec![attach_event(&create_connection_state(), "conn_1", SESSION)],
        );
        let (_, grant, _) = last_sync(&effects);
        let (state, effects) = run_effects(
            &state,
            vec![SessionEvent::SessionDeleted {
                session_id: SESSION.to_string(),
            }],
        );
        assert_eq!(checks(&effects), vec![(1, AttachmentOutcome::Closed)]);
        let (state, effects) = run_effects(&state, vec![synced(grant, SESSION)]);
        assert!(state.sessions().get(SESSION).is_none());
        assert!(effects.is_empty());
    }

    #[test]
    fn disposal_drains_only_when_all_revokes_settle() {
        let initial = create_connection_state();
        let idle = transition_connection(initial, SessionEvent::Disposed);
        assert_eq!(idle.effects, vec![ConnectionEffect::NotifyDrained]);
        assert!(is_connection_disposed(&idle.state));

        let first = attached();
        let (state, effects) = run_effects(&first, vec![attach_event(&first, "conn_other", OTHER)]);
        let (_, other_grant, _) = last_sync(&effects);
        let disposed = transition_connection(state, SessionEvent::Disposed);
        assert_eq!(disposed.effects.len(), 3);
        assert!(controls(&disposed.effects).is_empty());
        assert!(checks(&disposed.effects).contains(&(1, AttachmentOutcome::Closed)));
        assert!(checks(&disposed.effects).contains(&(3, AttachmentOutcome::Closed)));
        assert!(!disposed.effects.contains(&ConnectionEffect::NotifyDrained));
        assert!(!is_attached_connection(&disposed.state, SESSION, "conn_1"));
        assert_eq!(select_attachment(&disposed.state, SESSION, "conn_1"), None);

        let (_, revoke, allow) = last_sync(&disposed.effects);
        assert!(!allow);
        let after_first = transition_connection(disposed.state, synced(revoke, SESSION));
        assert!(after_first.effects.is_empty());
        let after_other = transition_connection(after_first.state, synced(other_grant, OTHER));
        let (_, other_revoke, allow) = last_sync(&after_other.effects);
        assert!(!allow);
        assert!(
            !after_other
                .effects
                .contains(&ConnectionEffect::NotifyDrained)
        );
        let drained = transition_connection(after_other.state, synced(other_revoke, OTHER));
        assert_eq!(drained.effects, vec![ConnectionEffect::NotifyDrained]);
        assert!(drained.state.sessions().is_empty());

        let disposed_idle =
            transition_connection(create_connection_state(), SessionEvent::Disposed);
        let request =
            transition_connection(disposed_idle.state.clone(), started("req_1", "conn_1"));
        assert_eq!(request.state, disposed_idle.state);
        match &settlements(&request.effects)[0].1 {
            RequestSettlement::Err(error) => assert!(error.message.contains("no action ran")),
            other => panic!("unexpected {other:?}"),
        }
        let late = transition_connection(
            disposed_idle.state.clone(),
            SessionEvent::AttachStarted {
                session_id: SESSION.to_string(),
                attempt: select_next_attempt(&disposed_idle.state),
                connection_id: "conn_1".to_string(),
            },
        );
        assert!(late.effects.is_empty());
    }
}
