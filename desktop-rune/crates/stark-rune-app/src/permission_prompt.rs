//! Permission prompt panel — Stark's frontend for the backend permission
//! service (`permission.asked` era gaps closed by polling).
//!
//! Contract (backend `stark-server` permissions routes):
//! - `GET /api/session/{id}/permission` → `{data:[PermissionRequest]}` pending asks.
//! - `POST /api/session/{id}/permission/{request_id}/reply`
//!   `{decision:"once"|"always"|"reject", message?}`.
//!
//! The panel owns the dock while an ask is pending (like the ask panel);
//! replies fire optimistically and the next poll reconciles (a still-
//! pending ask reappears if the reply POST failed).

use rune::{col, row, text, El};

use crate::rune_transcript::{RuneTranscriptState, Thread, TranscriptHost};

fn ink(hex: &'static str) -> rune::Color {
    rune::color::hex(hex).unwrap_or(rune::Color::BLACK)
}

fn rgba(r: f32, g: f32, b: f32, a: f32) -> rune::Color {
    rune::Color {
        r: r / 255.0,
        g: g / 255.0,
        b: b / 255.0,
        a,
    }
}

/// One pending backend permission request.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PermissionAsk {
    pub id: String,
    pub action: String,
    pub resources: Vec<String>,
    pub message: Option<String>,
    pub save: Vec<String>,
}

impl PermissionAsk {
    pub fn from_json(v: &serde_json::Value) -> Self {
        let list = |key: &str| {
            v.get(key)
                .and_then(serde_json::Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        Self {
            id: v
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
            action: v
                .get("action")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
            resources: list("resources"),
            message: v
                .get("message")
                .and_then(serde_json::Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_string),
            save: list("save"),
        }
    }
}

/// Poll pending permission asks for this thread (throttled; native sync
/// fetch like the child-runs poll, wasm via a one-shot fetch channel).
pub fn poll_permission_ask(
    thread: &mut RuneTranscriptState,
    clock: f64,
    tx: &mut rune::Tx,
) -> bool {
    if thread.permission_ask.is_some() {
        tx.wake_after(std::time::Duration::from_millis(100));
    }
    if !thread.chat_ready || thread.chat_id.trim().is_empty() {
        return false;
    }
    if clock - thread.permission_fetched_at < 0.5 {
        return false;
    }
    thread.permission_fetched_at = clock;
    #[cfg(not(target_arch = "wasm32"))]
    {
        let path = format!("/api/session/{}/permission", thread.chat_id);
        let Ok(value) = crate::transport::get_json(&thread.api_host, thread.api_port, &path) else {
            return false;
        };
        let ask = value
            .get("data")
            .and_then(serde_json::Value::as_array)
            .and_then(|rows| rows.first())
            .map(PermissionAsk::from_json)
            .filter(|ask| !ask.id.is_empty());
        let changed = thread.permission_ask != ask;
        if changed {
            thread.permission_ask = ask;
        }
        changed
    }
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(rx) = thread.permission_inbox.as_ref() {
            return match rx.try_recv() {
                Ok(Ok(ask)) => {
                    thread.permission_inbox = None;
                    let changed = thread.permission_ask != ask;
                    thread.permission_ask = ask;
                    changed
                }
                Ok(Err(_)) => {
                    thread.permission_inbox = None;
                    false
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    tx.wake_after(std::time::Duration::from_millis(100));
                    false
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    thread.permission_inbox = None;
                    false
                }
            };
        }
        if thread.permission_ask.is_some() {
            return false;
        }
        let path = format!("/api/session/{}/permission", thread.chat_id);
        let (tx2, rx) = std::sync::mpsc::channel();
        thread.permission_inbox = Some(rx);
        wasm_bindgen_futures::spawn_local(async move {
            let result = crate::transport::fetch_json(&path)
                .await
                .map(|value| {
                    value
                        .get("data")
                        .and_then(serde_json::Value::as_array)
                        .and_then(|rows| rows.first())
                        .map(PermissionAsk::from_json)
                        .filter(|ask| !ask.id.is_empty())
                })
                .map_err(|e| e.to_string());
            let _ = tx2.send(result);
        });
        false
    }
}

/// Reply to the pending ask (`once` | `always` | `reject`) and clear it
/// optimistically; the next poll restores it if the POST failed.
pub fn reply_permission(thread: &mut RuneTranscriptState, decision: &str) {
    let Some(ask) = thread.permission_ask.take() else {
        return;
    };
    let path = format!(
        "/api/session/{}/permission/{}/reply",
        thread.chat_id, ask.id
    );
    let body = serde_json::json!({ "decision": decision });
    #[cfg(not(target_arch = "wasm32"))]
    {
        let host = thread.api_host.clone();
        let port = thread.api_port;
        std::thread::spawn(move || {
            let _ = crate::transport::send_json(&host, port, "POST", &path, &body);
        });
    }
    #[cfg(target_arch = "wasm32")]
    {
        wasm_bindgen_futures::spawn_local(async move {
            let _ = crate::transport::fetch_send("POST", &path, Some(&body)).await;
        });
    }
}

/// The dock panel shown while a permission ask is pending: action +
/// resources + message, with Allow once / Always (when saveable) / Reject.
pub fn permission_panel<S: TranscriptHost + 'static>(
    thread: &RuneTranscriptState,
    which: Thread,
) -> El {
    let Some(ask) = &thread.permission_ask else {
        return col().key("permission-panel-empty");
    };
    let title = ask
        .message
        .clone()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| format!("Permission to {}", ask.action));
    let mut panel = col()
        .key("permission-panel")
        .w_full()
        .gap(8.0)
        .px(14.0)
        .py(12.0)
        .radius(12.0)
        .fill(ink("#111114"))
        .border(1.0, rgba(255.0, 255.0, 255.0, 0.12))
        .border_layout()
        .child(
            text(title)
                .key("permission-title")
                .font(rune::tok::TextStyle::new(13.0, 600.0))
                .color(ink("#ececf1")),
        );
    if !ask.resources.is_empty() {
        let mut resources = col().key("permission-resources").gap(2.0);
        for resource in &ask.resources {
            resources = resources.child(
                text(resource.clone())
                    .font(rune::tok::TextStyle::new(11.5, 400.0).mono())
                    .color(ink("#9a9da8")),
            );
        }
        panel = panel.child(resources);
    }
    let button = |key: &'static str, label: &'static str, decision: &'static str, danger: bool| {
        let decision = decision.to_string();
        row()
            .key(key)
            .role("button")
            .focusable(true)
            .label(label)
            .items_center()
            .px(12.0)
            .py(7.0)
            .radius(999.0)
            .fill(if danger {
                ink("#3a2226")
            } else {
                rgba(255.0, 255.0, 255.0, 0.08)
            })
            .hover(if danger {
                ink("#472a2f")
            } else {
                rgba(255.0, 255.0, 255.0, 0.14)
            })
            .on_press(move |s: &mut S, _tx: &mut rune::Tx| {
                reply_permission(s.thread_mut(which), &decision);
            })
            .child(
                text(label.to_string())
                    .font(rune::tok::TextStyle::new(12.0, 600.0))
                    .color(if danger {
                        ink("#f3b8c0")
                    } else {
                        ink("#ececf1")
                    }),
            )
    };
    let mut actions = row()
        .key("permission-actions")
        .w_full()
        .gap(8.0)
        .items_center()
        .child(button("permission-allow-once", "Allow once", "once", false));
    if !ask.save.is_empty() {
        actions = actions.child(button(
            "permission-allow-always",
            "Always allow",
            "always",
            false,
        ));
    }
    actions = actions.child(button("permission-reject", "Reject", "reject", true));
    panel.child(actions)
}
