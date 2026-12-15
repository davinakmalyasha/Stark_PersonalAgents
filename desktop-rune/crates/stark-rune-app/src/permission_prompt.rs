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

use crate::rune_transcript::RuneTranscriptState;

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
