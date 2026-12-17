//! Permission transport — Stark's frontend for the backend permission
//! service. Rendering/state machine is canonical
//! (`session_view::dock::permission`, OpenCode's `session-permission-dock`);
//! this module only moves wire data:
//!
//! - `GET /api/session/{id}/permission` → `{data:[…]}` pending asks, parsed
//!   with canonical `opencode_kit::model::parse_permission` (the backend
//!   mirrors upstream `session.permission.list`, incl. `metadata.input` /
//!   `metadata.required` / `save`), stored FIFO on the thread.
//! - `POST /api/session/{id}/permission/{request_id}/reply`
//!   `{decision:"once"|"always"|"reject"}`; removal is optimistic and the
//!   next poll reconciles (a still-pending ask reappears if the POST failed).
//!
//! `permission.asked` events go only to the global broadcast, not per-chat
//! SSE, hence the list poll (throttled like the child-runs poll).

use opencode_kit::model::Pending;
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

/// Parse a `{data:[…]}` permission-list response into canonical pendings.
pub fn pending_from_list(v: &serde_json::Value) -> Vec<Pending> {
    v.get("data")
        .and_then(serde_json::Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(opencode_kit::model::parse_permission)
                .collect()
        })
        .unwrap_or_default()
}

/// Poll pending permission asks for this thread (throttled; native sync
/// fetch like the child-runs poll, wasm via a one-shot fetch channel).
pub fn poll_permission_ask(
    thread: &mut RuneTranscriptState,
    clock: f64,
    tx: &mut rune::Tx,
) -> bool {
    if !thread.permission_pending.is_empty() {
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
        let pending = pending_from_list(&value);
        let changed = thread.permission_pending != pending;
        if changed {
            thread.permission_pending = pending;
        }
        changed
    }
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(rx) = thread.permission_inbox.as_ref() {
            return match rx.try_recv() {
                Ok(Ok(pending)) => {
                    thread.permission_inbox = None;
                    let changed = thread.permission_pending != pending;
                    thread.permission_pending = pending;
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
        let path = format!("/api/session/{}/permission", thread.chat_id);
        let (tx2, rx) = std::sync::mpsc::channel();
        thread.permission_inbox = Some(rx);
        wasm_bindgen_futures::spawn_local(async move {
            let result = crate::transport::fetch_json(&path)
                .await
                .map(|value| pending_from_list(&value))
                .map_err(|e| e.to_string());
            let _ = tx2.send(result);
        });
        false
    }
}

/// Reply to permission `id` (`once` | `always` | `reject`) and remove it
/// optimistically; the next poll restores it if the POST failed.
pub fn reply_permission(thread: &mut RuneTranscriptState, id: &str, decision: &str) {
    let Some(at) = thread.permission_pending.iter().position(|p| p.id() == id) else {
        return;
    };
    let ask = thread.permission_pending.remove(at);
    let session = if ask.session().is_empty() {
        thread.chat_id.clone()
    } else {
        ask.session().to_string()
    };
    let path = format!("/api/session/{}/permission/{}/reply", session, id);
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

/// Answer every non-`required` pending ask on this thread with "once"
/// (upstream auto-accept semantics), when `on`. Called from host polls
/// with the host's own pref value so the reply decision and the canonical
/// dock's `dock_auto_accept` filter always read the same source.
pub fn answer_auto_accepted_with(thread: &mut RuneTranscriptState, on: bool) {
    if !on {
        return;
    }
    let ids: Vec<String> = thread
        .permission_pending
        .iter()
        .filter_map(|p| match p {
            Pending::Permission {
                id,
                required: false,
                ..
            } => Some(id.clone()),
            _ => None,
        })
        .collect();
    for id in ids {
        reply_permission(thread, &id, "once");
    }
}

/// Functional permission panel for Stark-owned surfaces that cannot mount
/// the canonical dock (drill panel, background canvas cards): the
/// canonical permission face owns the primary surface, and upstream has
/// no card/drill equivalent. Shows the FIFO head (the canonical queue
/// drains through successive polls), with Allow once / Always (when
/// saveable) / Reject replying over the same transport.
pub fn permission_panel<S: TranscriptHost + 'static>(
    thread: &RuneTranscriptState,
    which: Thread,
) -> El {
    let Some(Pending::Permission {
        id,
        action,
        resources,
        message,
        can_save,
        ..
    }) = thread.permission_pending.first()
    else {
        return col().key("permission-panel-empty");
    };
    let id = id.clone();
    let title = if message.trim().is_empty() {
        format!("Permission to {action}")
    } else {
        message.clone()
    };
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
    if thread.permission_pending.len() > 1 {
        panel = panel.child(
            text(format!(
                "{} more waiting",
                thread.permission_pending.len() - 1
            ))
            .key("permission-queue-count")
            .font(rune::tok::TextStyle::new(11.0, 400.0))
            .color(ink("#9a9da8")),
        );
    }
    if !resources.is_empty() {
        let mut res = col().key("permission-resources").gap(2.0);
        for resource in resources {
            res = res.child(
                text(resource.clone())
                    .font(rune::tok::TextStyle::new(11.5, 400.0).mono())
                    .color(ink("#9a9da8")),
            );
        }
        panel = panel.child(res);
    }
    let button = |key: &'static str, label: &'static str, decision: &'static str, danger: bool| {
        let ask_id = id.clone();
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
                reply_permission(s.thread_mut(which), &ask_id, decision);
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
    if *can_save {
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
