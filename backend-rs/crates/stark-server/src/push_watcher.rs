//! Push watcher — poll-based port of upstream
//! `packages/core/src/push/watcher.ts`.
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/push/watcher.ts):
//! upstream subscribes to bus events (execution started/succeeded/
//! failed/interrupted, form/permission created+replied, inbox
//! enqueued, viewed). Stark has no global bus, so this loop polls
//! run activity and pending question batches once a second:
//! - a chat seen running then gone finishes a turn (cached state
//!   errors classify the outcome; a still-running child suppresses
//!   a succeeded turn, like upstream's subagent rule);
//! - new broker batches notify (Approve-option batches as
//!   `permission`, everything else as `form` questions) and their
//!   disappearance clears them;
//! - outstanding turn notifications clear when the chat's row is
//!   updated again (a new prompt) past the turn time.
//!
//! Viewed/deleted clears hook their handlers directly. The push
//! `send` plugin hook is not honored (no push consumer is wired to the plugin host).

use super::*;

use std::collections::{HashMap, HashSet};

pub(crate) async fn push_watcher_loop(state: ServerState, shutdown: CancellationToken) {
    let mut seen_running: HashSet<String> = HashSet::new();
    let mut batches_seen: HashMap<String, String> = HashMap::new();
    let mut outstanding_turns: HashMap<String, i64> = HashMap::new();
    loop {
        if !sleep_or_shutdown(std::time::Duration::from_secs(1), &shutdown).await {
            break;
        }
        if !stark_core::push::has_devices(&state.store).await {
            continue;
        }
        watcher_tick(
            &state,
            &mut seen_running,
            &mut batches_seen,
            &mut outstanding_turns,
        )
        .await;
    }
}

async fn watcher_tick(
    state: &ServerState,
    seen_running: &mut HashSet<String>,
    batches_seen: &mut HashMap<String, String>,
    outstanding_turns: &mut HashMap<String, i64>,
) {
    // --- question batches (permission / form) ---
    let batches = state.questions.pending_batches();
    let current_batch_ids: HashSet<String> = batches
        .iter()
        .filter_map(|b| {
            b.get("batch_id")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    for batch in &batches {
        let Some(batch_id) = batch.get("batch_id").and_then(Value::as_str) else {
            continue;
        };
        if batches_seen.contains_key(batch_id) {
            continue;
        }
        let chat_id = batch
            .get("chat_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        batches_seen.insert(batch_id.to_string(), chat_id.clone());
        notify_batch(state, batch_id, &chat_id, batch).await;
    }
    let answered: Vec<String> = batches_seen
        .keys()
        .filter(|id| !current_batch_ids.contains(*id))
        .cloned()
        .collect();
    if !answered.is_empty() {
        for id in &answered {
            batches_seen.remove(id);
        }
        let store = state.store.clone();
        tokio::spawn(async move {
            stark_core::push::clear_notifications(&store, &answered, now_ms()).await;
        });
    }

    // --- turn finishes ---
    let active: HashSet<String> = state
        .runs
        .list_active()
        .iter()
        .filter_map(|entry| {
            entry
                .get("chat_id")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    for chat_id in &active {
        seen_running.insert(chat_id.clone());
    }
    let finished: Vec<String> = seen_running
        .iter()
        .filter(|id| !active.contains(*id))
        .cloned()
        .collect();
    for chat_id in finished {
        seen_running.remove(&chat_id);
        notify_turn_finished(state, &chat_id, outstanding_turns).await;
    }

    // --- clears on new prompt activity ---
    let mut cleared: Vec<String> = Vec::new();
    for (chat_id, turn_time) in outstanding_turns.clone() {
        if let Ok(Some(chat)) = state.store.get_chat(&chat_id).await {
            let updated = chat
                .get("updatedAt")
                .and_then(Value::as_str)
                .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
                .map(|t| t.timestamp_millis())
                .unwrap_or(0);
            if updated > turn_time {
                cleared.push(chat_id);
            }
        }
    }
    if !cleared.is_empty() {
        for chat_id in &cleared {
            outstanding_turns.remove(chat_id);
        }
        let store = state.store.clone();
        tokio::spawn(async move {
            stark_core::push::clear_notifications(&store, &cleared, now_ms()).await;
        });
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Walks to the top-level session (upstream `topLevel`).
async fn top_level(state: &ServerState, chat_id: &str) -> Option<Value> {
    let mut current_id = chat_id.to_string();
    for _ in 0..32 {
        let chat = state.store.get_chat(&current_id).await.ok().flatten()?;
        let parent = chat
            .get("parentChatId")
            .or_else(|| chat.get("parent_chat_id"))
            .and_then(Value::as_str)
            .filter(|parent| !parent.is_empty())
            .map(str::to_string);
        match parent {
            Some(parent) => current_id = parent,
            None => return Some(chat),
        }
    }
    None
}

fn chat_title(chat: &Value) -> String {
    chat.get("title")
        .and_then(Value::as_str)
        .filter(|title| !title.is_empty())
        .unwrap_or("Stark")
        .to_string()
}

fn chat_directory(chat: &Value) -> String {
    chat.get("workspacePath")
        .or_else(|| chat.get("workspace_path"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

async fn notify_batch(state: &ServerState, batch_id: &str, chat_id: &str, batch: &Value) {
    let questions = batch
        .get("questions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if questions.is_empty() {
        return;
    }
    let Some(top) = top_level(state, chat_id).await else {
        return;
    };
    let top_id = top
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(chat_id)
        .to_string();
    let is_approval = questions.iter().any(|question| {
        question
            .get("options")
            .and_then(Value::as_array)
            .is_some_and(|options| {
                options.iter().any(|option| {
                    option
                        .as_str()
                        .is_some_and(|text| text.eq_ignore_ascii_case("Approve"))
                })
            })
    });
    let first = &questions[0];
    let notification = if is_approval {
        let action = first
            .get("header")
            .and_then(Value::as_str)
            .unwrap_or("approval")
            .to_string();
        stark_core::push::Notification {
            id: batch_id.to_string(),
            kind: "permission".to_string(),
            session_id: top_id.clone(),
            directory: chat_directory(&top),
            time: now_ms(),
            title: chat_title(&top),
            body: format!("Needs permission: {action}"),
            data: json!({
                "requestID": batch_id,
                "replySessionID": chat_id,
                "action": action,
                "resources": questions.iter().filter_map(|q| q.get("question").and_then(Value::as_str)).collect::<Vec<_>>(),
                "decisions": ["once", "reject"],
            }),
            attention: true,
        }
    } else {
        let question_text = first
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let options: Vec<Value> = first
            .get("options")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|option| option.as_str())
                    .map(|label| json!({"label": label}))
                    .collect()
            })
            .unwrap_or_default();
        let mut field = json!({
            "key": first.get("id").and_then(Value::as_str).unwrap_or("q"),
            "type": "string",
        });
        if let Some(header) = first.get("header").and_then(Value::as_str) {
            field["title"] = json!(header);
        }
        if !question_text.is_empty() {
            field["description"] = json!(question_text);
        }
        if options.is_empty() {
            field["custom"] = json!(true);
        } else {
            field["options"] = json!(options);
        }
        let mut data = json!({
            "formID": batch_id,
            "replySessionID": chat_id,
            "kind": "question",
            "fieldCount": questions.len(),
            "fields": [field],
        });
        if questions.len() == 1 {
            data["inlineReply"] = json!(true);
        }
        stark_core::push::Notification {
            id: batch_id.to_string(),
            kind: "form".to_string(),
            session_id: top_id.clone(),
            directory: chat_directory(&top),
            time: now_ms(),
            title: chat_title(&top),
            body: if question_text.is_empty() {
                "Input needed".to_string()
            } else {
                question_text
            },
            data,
            attention: true,
        }
    };
    let store = state.store.clone();
    tokio::spawn(async move {
        stark_core::push::send_notification(&store, &notification).await;
    });
}

async fn notify_turn_finished(
    state: &ServerState,
    chat_id: &str,
    outstanding_turns: &mut HashMap<String, i64>,
) {
    let Some(chat) = state.store.get_chat(chat_id).await.ok().flatten() else {
        return;
    };
    let is_top = chat
        .get("parentChatId")
        .or_else(|| chat.get("parent_chat_id"))
        .and_then(Value::as_str)
        .is_none_or(|parent| parent.is_empty());
    if !is_top {
        return;
    }
    let cached = state.runs.state(Some(chat_id));
    let error_text = cached
        .as_ref()
        .and_then(|state| state.get("error"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let outcome = if error_text.is_some() {
        "failed"
    } else {
        "succeeded"
    };
    // A running subagent's report starts another turn: suppress.
    if outcome == "succeeded" {
        let chats = state.store.all_chats().await;
        let has_running_child = chats.iter().any(|child| {
            child
                .get("parentChatId")
                .or_else(|| child.get("parent_chat_id"))
                .and_then(Value::as_str)
                == Some(chat_id)
                && child
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| state.runs.is_running(id))
        });
        if has_running_child {
            return;
        }
    }
    let report = cached
        .as_ref()
        .and_then(|state| state.pointer("/outputs/agent_report"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let text: String = report
        .chars()
        .rev()
        .take(500)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    let mut data = json!({"outcome": outcome});
    if !text.trim().is_empty() {
        data["text"] = json!(text.trim());
    }
    if let Some(error) = error_text {
        data["error"] = json!({"type": "error", "message": error});
    }
    let notification = stark_core::push::Notification {
        id: chat_id.to_string(),
        kind: "turn".to_string(),
        session_id: chat_id.to_string(),
        directory: chat_directory(&chat),
        time: now_ms(),
        title: chat_title(&chat),
        body: if outcome == "succeeded" {
            "Finished".to_string()
        } else {
            "Failed".to_string()
        },
        data,
        attention: false,
    };
    outstanding_turns.insert(chat_id.to_string(), notification.time);
    let store = state.store.clone();
    tokio::spawn(async move {
        stark_core::push::send_notification(&store, &notification).await;
    });
}

/// Direct clear hook for the session view route (`session.viewed`
/// with the 5s rule, upstream watcher).
pub(crate) async fn push_on_viewed(state: &ServerState, session_id: &str, idle_ms: i64) {
    if now_ms() - idle_ms < 5_000 {
        return;
    }
    let store = state.store.clone();
    let session_id = session_id.to_string();
    tokio::spawn(async move {
        stark_core::push::clear_notifications(&store, &[session_id], now_ms()).await;
    });
}

/// Direct clear hook for session deletion (upstream watcher +
/// PushList.forgetSession on SessionEvent.Deleted).
pub(crate) async fn push_on_deleted(state: &ServerState, session_id: &str) {
    let store = state.store.clone();
    let session_id = session_id.to_string();
    tokio::spawn(async move {
        stark_core::push::forget_session(&store, &session_id).await;
        stark_core::push::clear_session_notifications(&store, &session_id, now_ms()).await;
    });
}
