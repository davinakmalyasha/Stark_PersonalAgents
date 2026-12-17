//! Session history: fork, checkpoint restore, and the queued-prompt pullout.
//!
//! These are the OpenCode session commands, drawn with Stark's existing modal
//! and composer language. Fork lists the chat's user prompts newest-first and
//! branches *before* the chosen prompt, putting that prompt back in the new
//! chat's composer. Checkpoints wrap the server's run snapshots behind a
//! two-step restore so file state can be rolled back without a confirmation
//! dialog stack. The queue sits under the transcript, attached to the composer,
//! and lists prompts the running turn still has to consume.
//!
//! The shell owns one [`SessionHistoryState`]; each thread owns its fork
//! request and queue, so both transcript and canvas cards use the same code.

use chrono::{Datelike, Local, Timelike};
use rune::{col, row, text, text_input, El, ScrollSpec, TextStyle};

use crate::chats::ChatAttachment;
use crate::rune_transcript::RuneTranscriptState;

/// The two session-history surfaces. Both are the same modal with a different
/// starting tab, like the reference implementation's separate commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HistoryTab {
    #[default]
    Fork,
    Checkpoints,
}

impl HistoryTab {
    fn label(self) -> &'static str {
        match self {
            HistoryTab::Fork => "Fork",
            HistoryTab::Checkpoints => "Checkpoints",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SnapshotFile {
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SnapshotGroup {
    pub run_id: String,
    /// Unix seconds, as the checkpoint manifest stores it.
    pub created_at: i64,
    pub files: Vec<SnapshotFile>,
    pub total_size: u64,
}

/// A finished fork: the new chat and the prompt it was branched before.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ForkOk {
    pub workspace_id: String,
    pub chat_id: String,
    /// Source chat this fork was copied from (for the timeline's
    /// "Forked from …" breadcrumb).
    pub source_id: String,
    pub title: String,
    pub prompt: String,
    pub attachments: Vec<ChatAttachment>,
}

/// One prompt waiting behind the active turn. `kind` is the server's
/// `steering` or `follow_up` queue.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QueueItem {
    pub kind: String,
    pub text: String,
    /// Server inbox id (the client-minted id the admission carries);
    /// empty for demo rows. The canonical inbox mirrors these ids so a
    /// pending prompt keeps its row when delivered as a user message.
    pub id: String,
    /// Wire delivery (`steer` | `queue`); empty when unknown.
    pub delivery: String,
}

/// Per-thread queue poll and the composer's steer request.
#[derive(Default)]
pub struct SessionQueue {
    pub items: Vec<QueueItem>,
    pub error: Option<String>,
    pub last_poll: f64,
    pub inbox: Option<std::sync::mpsc::Receiver<Result<Vec<QueueItem>, String>>>,
    pub send_inbox: Option<std::sync::mpsc::Receiver<Result<(), String>>>,
    pending_send: Option<String>,
}

impl std::fmt::Debug for SessionQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionQueue")
            .field("items", &self.items.len())
            .field("error", &self.error)
            .field("inbox", &self.inbox.is_some())
            .field("send_inbox", &self.send_inbox.is_some())
            .finish()
    }
}

impl Clone for SessionQueue {
    fn clone(&self) -> Self {
        Self {
            items: self.items.clone(),
            error: self.error.clone(),
            last_poll: self.last_poll,
            inbox: None,
            send_inbox: None,
            pending_send: self.pending_send.clone(),
        }
    }
}

/// Shell-owned modal state. `env` keeps the endpoint a checkpoint load or
/// restore should use after the active session changes underneath the sheet.
pub struct SessionHistoryState {
    pub open: bool,
    pub tab: HistoryTab,
    pub query: rune::TextEdit,
    pub selected: usize,
    pub checkpoints_loaded: bool,
    pub checkpoints_loading: bool,
    pub checkpoints_error: Option<String>,
    pub checkpoints_notice: Option<String>,
    pub groups: Vec<SnapshotGroup>,
    pub confirm_restore: Option<String>,
    pub restoring: Option<String>,
    inbox: Option<std::sync::mpsc::Receiver<CheckpointMsg>>,
    endpoint: Option<(String, u16, String)>,
}

impl Default for SessionHistoryState {
    fn default() -> Self {
        Self {
            open: false,
            tab: HistoryTab::Fork,
            query: rune::TextEdit::new(""),
            selected: 0,
            checkpoints_loaded: false,
            checkpoints_loading: false,
            checkpoints_error: None,
            checkpoints_notice: None,
            groups: Vec::new(),
            confirm_restore: None,
            restoring: None,
            inbox: None,
            endpoint: None,
        }
    }
}

impl std::fmt::Debug for SessionHistoryState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHistoryState")
            .field("open", &self.open)
            .field("tab", &self.tab)
            .field("query", &self.query.text)
            .field("groups", &self.groups.len())
            .field("loading", &self.checkpoints_loading)
            .field("restoring", &self.restoring)
            .finish()
    }
}

impl Clone for SessionHistoryState {
    fn clone(&self) -> Self {
        Self {
            open: self.open,
            tab: self.tab,
            query: self.query.clone(),
            selected: self.selected,
            checkpoints_loaded: self.checkpoints_loaded,
            checkpoints_loading: self.checkpoints_loading,
            checkpoints_error: self.checkpoints_error.clone(),
            checkpoints_notice: self.checkpoints_notice.clone(),
            groups: self.groups.clone(),
            confirm_restore: self.confirm_restore.clone(),
            restoring: self.restoring.clone(),
            inbox: None,
            endpoint: self.endpoint.clone(),
        }
    }
}

enum CheckpointMsg {
    Loaded(Result<Vec<SnapshotGroup>, String>),
    Restored(Result<(bool, Vec<String>), String>),
}

/// The host boundary shared by the shell and test doubles.
pub trait SessionHistoryHost: 'static {
    fn history(&self) -> &SessionHistoryState;
    fn history_mut(&mut self) -> &mut SessionHistoryState;
    fn history_thread(&self) -> &RuneTranscriptState;
    fn history_thread_mut(&mut self) -> &mut RuneTranscriptState;
}

/// Open the modal on `tab`, capturing the active session's endpoint.
pub fn open_history(
    history: &mut SessionHistoryState,
    tab: HistoryTab,
    host: &str,
    port: u16,
    chat_id: &str,
) {
    history.open = true;
    history.tab = tab;
    history.query = rune::TextEdit::new("");
    history.query.focused = true;
    history.selected = 0;
    history.checkpoints_error = None;
    history.checkpoints_notice = None;
    history.confirm_restore = None;
    history.endpoint = Some((host.to_string(), port, chat_id.to_string()));
    if tab == HistoryTab::Checkpoints {
        start_checkpoint_load(history, false);
    }
}

pub fn close_history(history: &mut SessionHistoryState) {
    history.open = false;
    history.query.focused = false;
    history.confirm_restore = None;
}

/// Switch tabs. Entering Checkpoints lazily loads them once.
pub fn set_tab(history: &mut SessionHistoryState, tab: HistoryTab) {
    if history.tab == tab {
        return;
    }
    history.tab = tab;
    history.selected = 0;
    if tab == HistoryTab::Checkpoints {
        start_checkpoint_load(history, false);
    }
}

#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
fn start_checkpoint_load(history: &mut SessionHistoryState, force: bool) {
    if history.checkpoints_loading || (history.checkpoints_loaded && !force) {
        return;
    }
    let Some((host, port, chat_id)) = history.endpoint.clone() else {
        return;
    };
    if chat_id.trim().is_empty() {
        history.checkpoints_loaded = true;
        history.groups.clear();
        return;
    }
    history.checkpoints_loading = true;
    history.checkpoints_error = None;
    let (tx, rx) = std::sync::mpsc::channel();
    history.inbox = Some(rx);
    let path = format!("/api/chats/{chat_id}/snapshots?workspace_path=");
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let result =
            crate::transport::get_json(&host, port, &path).map(|value| parse_groups(&value));
        let _ = tx.send(CheckpointMsg::Loaded(result));
    });
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let result = crate::transport::fetch_json(&path)
            .await
            .map(|value| parse_groups(&value));
        let _ = tx.send(CheckpointMsg::Loaded(result));
    });
}

/// First press arms the row; the second starts the restore.
pub fn arm_restore(history: &mut SessionHistoryState, run_id: &str) {
    if history.restoring.is_some() {
        return;
    }
    if history.confirm_restore.as_deref() == Some(run_id) {
        restore_checkpoint(history, run_id);
    } else {
        history.confirm_restore = Some(run_id.to_string());
        history.checkpoints_notice = None;
    }
}

pub fn cancel_restore(history: &mut SessionHistoryState) {
    history.confirm_restore = None;
}

#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
fn restore_checkpoint(history: &mut SessionHistoryState, run_id: &str) {
    let Some((host, port, chat_id)) = history.endpoint.clone() else {
        return;
    };
    history.confirm_restore = None;
    history.restoring = Some(run_id.to_string());
    history.checkpoints_error = None;
    let (tx, rx) = std::sync::mpsc::channel();
    history.inbox = Some(rx);
    let run = run_id.to_string();
    let path = format!("/api/chats/{chat_id}/runs/{run}/restore?workspace_path=");
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let result =
            crate::transport::send_json(&host, port, "POST", &path, &serde_json::json!({}))
                .and_then(parse_restore);
        let _ = tx.send(CheckpointMsg::Restored(result));
    });
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let result = crate::transport::fetch_send("POST", &path, Some(&serde_json::json!({})))
            .await
            .and_then(parse_restore);
        let _ = tx.send(CheckpointMsg::Restored(result));
    });
}

/// Drain checkpoint loads and restores. Wakes while a request is in flight.
pub fn poll_history(history: &mut SessionHistoryState, tx: &mut rune::Tx) -> bool {
    let mut changed = false;
    if let Some(msg) = history.inbox.as_ref().and_then(|rx| rx.try_recv().ok()) {
        history.inbox = None;
        match msg {
            CheckpointMsg::Loaded(Ok(groups)) => {
                history.groups = groups;
                history.checkpoints_loading = false;
                history.checkpoints_loaded = true;
                history.checkpoints_error = None;
            }
            CheckpointMsg::Loaded(Err(message)) => {
                history.checkpoints_loading = false;
                history.checkpoints_error = Some(message);
            }
            CheckpointMsg::Restored(Ok((ok, messages))) => {
                history.restoring = None;
                history.checkpoints_notice = Some(if ok {
                    "Files restored.".to_string()
                } else if messages.is_empty() {
                    "Some files were skipped.".to_string()
                } else {
                    format!("Some files were skipped: {}", messages.join("; "))
                });
            }
            CheckpointMsg::Restored(Err(message)) => {
                history.restoring = None;
                history.checkpoints_error = Some(format!("Restore failed: {message}"));
            }
        }
        changed = true;
    }
    if history.inbox.is_some() {
        tx.wake_after(std::time::Duration::from_millis(100));
    }
    changed
}

fn parse_groups(value: &serde_json::Value) -> Vec<SnapshotGroup> {
    value
        .get("groups")
        .and_then(serde_json::Value::as_array)
        .map(|groups| {
            groups
                .iter()
                .filter_map(|group| {
                    let run_id = group.get("run_id")?.as_str()?.to_string();
                    let created_at = group
                        .get("created_at")
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or(0);
                    let files = group
                        .get("files")
                        .and_then(serde_json::Value::as_array)
                        .map(|files| {
                            files
                                .iter()
                                .filter_map(|file| {
                                    Some(SnapshotFile {
                                        path: file.get("path")?.as_str()?.to_string(),
                                        size: file
                                            .get("size")
                                            .and_then(serde_json::Value::as_u64)
                                            .unwrap_or(0),
                                    })
                                })
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    let total_size = group
                        .get("total_size")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or_else(|| files.iter().map(|file| file.size).sum());
                    Some(SnapshotGroup {
                        run_id,
                        created_at,
                        files,
                        total_size,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_restore(value: serde_json::Value) -> Result<(bool, Vec<String>), String> {
    if let Some(error) = value.get("error").and_then(serde_json::Value::as_str) {
        return Err(error.to_string());
    }
    let ok = value
        .get("ok")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let messages = value
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Ok((ok, messages))
}

/// User prompts newest-first, the list the fork picker searches.
pub fn fork_rows(rows: &[crate::rune_transcript::RowData]) -> Vec<(String, String, String)> {
    rows.iter()
        .rev()
        .filter(|row| row.role == "user")
        .map(|row| {
            (
                row.key.clone(),
                row.body.replace(['\n', '\r'], " ").trim().to_string(),
                crate::rune_transcript::clock(&row.at),
            )
        })
        .filter(|(_, body, _)| !body.is_empty())
        .collect()
}

/// Start a fork before `message_id`. Result lands in `fork_open` (the shell
/// opens the new chat there) or `fork_error`.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
pub fn start_fork(thread: &mut RuneTranscriptState, message_id: String) {
    if thread.fork_inbox.is_some() || thread.fork_busy.is_some() {
        return;
    }
    let Some((workspace_id, chat_id)) = current_ids(thread) else {
        thread.fork_error = Some("Open a saved chat before forking.".to_string());
        return;
    };
    let Some(row) = thread
        .rows
        .iter()
        .find(|row| row.key == message_id && row.role == "user")
        .cloned()
    else {
        return;
    };
    thread.fork_error = None;
    thread.fork_busy = Some(message_id.clone());
    let prompt = row.body.clone();
    let attachments = row.attachments.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    thread.fork_inbox = Some(rx);
    let host = thread.api_host.clone();
    let port = thread.api_port;
    let source_id = chat_id.clone();
    let path = format!("/api/workspaces/{workspace_id}/chats/{chat_id}/fork");
    let body = serde_json::json!({"before": message_id});
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let result = crate::transport::send_json(&host, port, "POST", &path, &body)
            .and_then(|value| parse_fork(value, &workspace_id, &source_id, prompt, attachments));
        let _ = tx.send(result);
    });
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let result = crate::transport::fetch_send("POST", &path, Some(&body))
            .await
            .and_then(|value| parse_fork(value, &workspace_id, &source_id, prompt, attachments));
        let _ = tx.send(result);
    });
}

fn parse_fork(
    value: serde_json::Value,
    workspace_id: &str,
    source_id: &str,
    prompt: String,
    attachments: Vec<ChatAttachment>,
) -> Result<ForkOk, String> {
    if let Some(error) = value.get("error").and_then(serde_json::Value::as_str) {
        return Err(error.to_string());
    }
    let chat_id = value
        .get("id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    if chat_id.is_empty() {
        return Err("The fork did not return a chat.".to_string());
    }
    let title = value
        .get("title")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("Fork")
        .to_string();
    Ok(ForkOk {
        workspace_id: workspace_id.to_string(),
        chat_id,
        source_id: source_id.to_string(),
        title,
        prompt,
        attachments,
    })
}

/// Drain one thread's fork request. Returns true when state changed.
pub fn poll_fork(thread: &mut RuneTranscriptState, tx: &mut rune::Tx) -> bool {
    let Some(rx) = thread.fork_inbox.as_ref() else {
        return false;
    };
    match rx.try_recv() {
        Ok(result) => {
            thread.fork_inbox = None;
            thread.fork_busy = None;
            match result {
                Ok(ok) => thread.fork_open = Some(ok),
                Err(message) => thread.fork_error = Some(message),
            }
            true
        }
        Err(std::sync::mpsc::TryRecvError::Empty) => {
            tx.wake_after(std::time::Duration::from_millis(100));
            false
        }
        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
            thread.fork_inbox = None;
            thread.fork_busy = None;
            thread.fork_error = Some("The fork request stopped.".to_string());
            true
        }
    }
}

/// Delivery-aware queue send. `delivery` follows `vendor/opencode`
/// `session/inbox.ts`: `steer` joins the running turn, `queue` waits for it.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
pub fn start_queue_send_with_delivery(
    thread: &mut RuneTranscriptState,
    prompt: String,
    delivery: &str,
) -> bool {
    if !thread.services_auto || thread.queue.send_inbox.is_some() {
        return false;
    }
    let Some((_, chat_id)) = current_ids(thread) else {
        return false;
    };
    if thread.queue.error.as_deref() == Some(NEED_SAVED_CHAT) {
        thread.queue.error = None;
    }
    let host = thread.api_host.clone();
    let port = thread.api_port;
    let id = crate::stream::next_message_id();
    let (tx, rx) = std::sync::mpsc::channel();
    thread.queue.send_inbox = Some(rx);
    thread.queue.pending_send = Some(prompt.clone());
    // Queue rows read the prompt back immediately; the next `/api/inbox`
    // poll replaces this optimistic row with the server's copy.
    // Kind follows the server's inbox vocabulary (`steering` vs `follow_up`).
    let queued_kind = if delivery == "queue" {
        "follow_up"
    } else {
        "steering"
    };
    thread.queue.items.push(QueueItem {
        kind: queued_kind.to_string(),
        text: prompt.clone(),
        id: id.clone(),
        delivery: delivery.to_string(),
    });
    let delivery_owned = delivery.to_string();
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let _ = tx.send(queue_send(
            &host,
            port,
            &chat_id,
            &id,
            &prompt,
            &delivery_owned,
        ));
    });
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let ok = if delivery_owned == "queue" {
            crate::transport::fetch_followup(&chat_id, &id, &prompt).await
        } else {
            crate::transport::fetch_steer(&chat_id, &id, &prompt).await
        };
        let _ = tx.send(if ok {
            Ok(())
        } else {
            Err("The run did not accept the prompt.".to_string())
        });
    });
    true
}

const NEED_SAVED_CHAT: &str = "Open a saved chat before queueing a prompt.";

#[cfg(not(target_arch = "wasm32"))]
fn queue_send(
    host: &str,
    port: u16,
    chat_id: &str,
    id: &str,
    prompt: &str,
    delivery: &str,
) -> Result<(), String> {
    let ok = if delivery == "queue" {
        crate::transport::post_followup(host, port, chat_id, id, prompt)
    } else {
        crate::transport::post_steer(host, port, chat_id, id, prompt)
    };
    if ok {
        Ok(())
    } else {
        Err("The run did not accept the prompt.".to_string())
    }
}

/// Poll `/api/inbox` while a turn runs and drain the composer's steer result.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
pub fn poll_queue(thread: &mut RuneTranscriptState, clock: f64, tx: &mut rune::Tx) -> bool {
    let mut changed = false;
    if let Some(result) = thread
        .queue
        .send_inbox
        .as_ref()
        .and_then(|rx| rx.try_recv().ok())
    {
        thread.queue.send_inbox = None;
        let pending = thread.queue.pending_send.take();
        match result {
            Ok(()) => {
                thread.queue.error = None;
                thread.queue.last_poll = 0.0;
            }
            Err(message) => {
                thread.queue.error = Some(message);
                if let Some(prompt) = pending {
                    if let Some(index) = thread
                        .queue
                        .items
                        .iter()
                        .rposition(|item| item.kind == "steering" && item.text == prompt)
                    {
                        thread.queue.items.remove(index);
                    }
                    if thread.edit.text.trim().is_empty() {
                        thread.edit = rune::TextEdit::new(&prompt);
                    }
                }
            }
        }
        changed = true;
    }
    if let Some(result) = thread
        .queue
        .inbox
        .as_ref()
        .and_then(|rx| rx.try_recv().ok())
    {
        thread.queue.inbox = None;
        thread.queue.last_poll = clock;
        // A stale poll during a stop is not worth an amber line.
        if let Ok(items) = result {
            if thread.queue.items != items {
                thread.queue.items = items;
                changed = true;
            }
            if !thread.queue.items.is_empty() {
                thread.queue.error = None;
            }
        }
    }
    let wants = thread.live || !thread.queue.items.is_empty();
    if thread.services_auto
        && wants
        && thread.queue.inbox.is_none()
        && clock - thread.queue.last_poll >= 1.5
    {
        if let Some((_, chat_id)) = current_ids(thread) {
            let host = thread.api_host.clone();
            let port = thread.api_port;
            thread.queue.last_poll = clock;
            let (tx, rx) = std::sync::mpsc::channel();
            thread.queue.inbox = Some(rx);
            let path = format!("/api/inbox?chat_id={chat_id}");
            #[cfg(not(target_arch = "wasm32"))]
            std::thread::spawn(move || {
                let result =
                    crate::transport::get_json(&host, port, &path).map(|value| parse_queue(&value));
                let _ = tx.send(result);
            });
            #[cfg(target_arch = "wasm32")]
            wasm_bindgen_futures::spawn_local(async move {
                let result = crate::transport::fetch_json(&path)
                    .await
                    .map(|value| parse_queue(&value));
                let _ = tx.send(result);
            });
        }
    }
    if thread.queue.inbox.is_some() || thread.queue.send_inbox.is_some() {
        tx.wake_after(std::time::Duration::from_millis(100));
    }
    changed
}

fn current_ids(thread: &RuneTranscriptState) -> Option<(String, String)> {
    let chat = thread.chat_id.trim();
    let workspace = thread.workspace_id.trim();
    if chat.is_empty() || workspace.is_empty() {
        None
    } else {
        Some((workspace.to_string(), chat.to_string()))
    }
}

fn parse_queue(value: &serde_json::Value) -> Vec<QueueItem> {
    value
        .get("items")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| {
                    // Durable inbox rows also carry notices; the queue shows
                    // prompts only.
                    item.get("kind")
                        .and_then(serde_json::Value::as_str)
                        .is_none_or(|kind| matches!(kind, "prompt" | "steering" | "follow_up"))
                })
                .filter_map(|item| {
                    let text = item
                        .get("text")
                        .or_else(|| item.get("body"))?
                        .as_str()?
                        .trim()
                        .to_string();
                    if text.is_empty() {
                        return None;
                    }
                    let delivery = item
                        .get("delivery")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    let kind = if delivery == "queue" {
                        "follow_up"
                    } else if delivery == "steer" {
                        "steering"
                    } else {
                        item.get("kind")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("steering")
                    };
                    Some(QueueItem {
                        kind: kind.to_string(),
                        text,
                        id: item
                            .get("id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        delivery: delivery.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The composer-attached queue pullout. `None` keeps the composer's pixels
/// unchanged when nothing is queued.
pub fn queue_panel(thread: &RuneTranscriptState) -> Option<El> {
    if thread.queue.items.is_empty() && thread.queue.error.is_none() {
        return None;
    }
    let count = thread.queue.items.len();
    let mut panel = col()
        .key("session-queue-panel")
        .role("status")
        .label(format!("{count} queued prompts"))
        .live_region(rune::LiveRegion::Polite)
        .w_full()
        .radius(12.0)
        .fill(ink("#0b0b0e"))
        .border(1.0, ink("#ffffff14"))
        .border_layout()
        .px(6.0)
        // The composer card sits over the last 10pt so the two read as one
        // attached surface, like the reference queue pullout.
        .pt(6.0)
        .pb(16.0)
        .mb(-10.0)
        .gap(1.0)
        .instant_changes();
    if count > 0 {
        panel = panel.child(
            text(format!("{count} queued").to_uppercase())
                .key("session-queue-count")
                .w_full()
                .px(6.0)
                .pt(2.0)
                .pb(3.0)
                .font({
                    let mut style = TextStyle::new(10.0, 530.0);
                    style.line_height = 14.0;
                    style.tracking = 0.5;
                    style
                })
                .color(ink("#71717a")),
        );
    }
    if let Some(error) = &thread.queue.error {
        panel = panel.child(
            text(error.clone())
                .key("session-queue-error")
                .w_full()
                .px(6.0)
                .py(3.0)
                .font(TextStyle::new(10.5, 400.0))
                .color(ink("#a1a1aae6")),
        );
    }
    if !thread.queue.items.is_empty() {
        let mut list = col()
            .key("session-queue-list")
            .w_full()
            .max_h(132.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .scroll_edge_fade(12.0);
        for (index, item) in thread.queue.items.iter().enumerate() {
            list = list.child(
                row()
                    .key(format!("session-queue-row-{index}"))
                    .w_full()
                    .h(32.0)
                    .items_center()
                    .gap(8.0)
                    .px(6.0)
                    .child(
                        text(item.text.clone())
                            .key(format!("session-queue-text-{index}"))
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate()
                            .help_when_truncated(item.text.clone())
                            .font(TextStyle::new(12.5, 440.0))
                            .color(ink("#d4d4d8")),
                    )
                    .child(
                        text(
                            if item.kind == "follow_up" {
                                "NEXT"
                            } else {
                                "STEER"
                            }
                            .to_string(),
                        )
                        .key(format!("session-queue-kind-{index}"))
                        .font({
                            let mut style = TextStyle::new(9.0, 550.0);
                            style.tracking = 0.45;
                            style
                        })
                        .color(ink("#52525b")),
                    ),
            );
        }
        panel = panel.child(list);
    }
    Some(panel)
}

/// Snapshot timestamp in local time (`Nov 9, 14:30`).
pub fn snapshot_time(seconds: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let Some(value) = chrono::DateTime::<chrono::Utc>::from_timestamp(seconds, 0) else {
        return String::new();
    };
    let local = value.with_timezone(&Local);
    format!(
        "{} {}, {:02}:{:02}",
        MONTHS.get(local.month0() as usize).copied().unwrap_or(""),
        local.day(),
        local.hour(),
        local.minute()
    )
}

fn file_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    }
}

fn ink(hex: &'static str) -> rune::Color {
    rune::color::hex(hex).unwrap_or(rune::Color::BLACK)
}

fn rgba(r: f32, g: f32, b: f32, a: f32) -> rune::Color {
    rune::Color { r, g, b, a }
}

fn style(size: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight)
}

/// Move the fork highlight, wrapping at both ends.
fn move_fork<S: SessionHistoryHost>(s: &mut S, delta: i32, tx: &mut rune::Tx) {
    let rows = fork_rows(&s.history_thread().rows);
    let matches = filtered_forks(&rows, &s.history().query.text);
    if matches.is_empty() {
        return;
    }
    let len = matches.len();
    let selected = s.history().selected.min(len - 1);
    let next = if delta >= 0 {
        (selected + 1) % len
    } else if selected == 0 {
        len - 1
    } else {
        selected - 1
    };
    s.history_mut().selected = next;
    tx.scroll_into_view(format!("history-fork-row-{}", matches[next].0));
}

fn filtered_forks(rows: &[(String, String, String)], query: &str) -> Vec<(String, String, String)> {
    let needle = query.trim().to_lowercase();
    rows.iter()
        .filter(|(_, body, _)| needle.is_empty() || body.to_lowercase().contains(&needle))
        .cloned()
        .collect()
}

fn run_fork<S: SessionHistoryHost>(s: &mut S, key: String) {
    start_fork(s.history_thread_mut(), key);
}

fn fork_key<S: SessionHistoryHost>(s: &mut S, key: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
    if !s.history().open || s.history().tab != HistoryTab::Fork {
        return false;
    }
    match &key.key {
        rune::Key::Escape => {
            close_history(s.history_mut());
            true
        }
        rune::Key::Up => {
            move_fork(s, -1, tx);
            true
        }
        rune::Key::Down => {
            move_fork(s, 1, tx);
            true
        }
        rune::Key::Enter if !key.mods.shift => {
            let rows = fork_rows(&s.history_thread().rows);
            let matches = filtered_forks(&rows, &s.history().query.text);
            if let Some((key, _, _)) = matches
                .get(s.history().selected.min(matches.len().saturating_sub(1)))
                .cloned()
            {
                run_fork(s, key);
            }
            true
        }
        _ => false,
    }
}

/// Wiring entry used by the shell's global key handler before the focused
/// text editor sees the key, like the palette's handler.
pub fn handle_key<S: SessionHistoryHost>(
    s: &mut S,
    key: &rune::KeyEvent,
    tx: &mut rune::Tx,
) -> bool {
    if !s.history().open {
        return false;
    }
    if s.history().tab == HistoryTab::Fork && fork_key(s, key, tx) {
        return true;
    }
    if key.key == rune::Key::Escape {
        close_history(s.history_mut());
        return true;
    }
    false
}

/// The one session-history modal.
pub fn history_overlay<S: SessionHistoryHost>(s: &S, width: f32, height: f32) -> El {
    let state = s.history();
    if !state.open {
        return rune::el().key("session-history-empty");
    }
    let rows = fork_rows(&s.history_thread().rows);
    let card_w = 560.0_f32.min((width - 32.0).max(0.0));
    // Fit the content like the reference fork dialog: two prompts make a
    // compact sheet, a long list caps and scrolls.
    let desired_h = match state.tab {
        HistoryTab::Fork => {
            188.0 + rows.len().min(8) as f32 * 42.0 + if rows.len() > 1 { 34.0 } else { 0.0 }
        }
        HistoryTab::Checkpoints => 196.0 + state.groups.len().min(4) as f32 * 78.0,
    };
    let card_h = desired_h.clamp(320.0, 560.0).min((height - 40.0).max(0.0));
    let title = if s.history_thread().title.trim().is_empty() {
        "Session".to_string()
    } else {
        s.history_thread().title.clone()
    };

    let head = row()
        .key("session-history-head")
        .w_full()
        .items_center()
        .justify_between()
        .px(20.0)
        .py(16.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], rgba(1.0, 1.0, 1.0, 0.08))
        .border_layout()
        .child(
            row()
                .items_center()
                .gap(12.0)
                .child(
                    rune::el()
                        .key("session-history-icon")
                        .size(36.0, 36.0)
                        .center()
                        .radius(8.0)
                        .fill(rgba(1.0, 1.0, 1.0, 0.04))
                        .border(1.0, rgba(1.0, 1.0, 1.0, 0.09))
                        .border_layout()
                        .child(
                            rune::el()
                                .size(18.0, 18.0)
                                .inert()
                                .shape(crate::icons::history(18.0, ink("#d4d4d8"))),
                        ),
                )
                .child(
                    col()
                        .child(
                            text("Session history".to_string())
                                .key("session-history-title")
                                .font({
                                    let mut style = style(14.0, 600.0);
                                    style.line_height = 20.0;
                                    style.tracking = -0.35;
                                    style
                                })
                                .color(ink("#f4f4f5")),
                        )
                        .child(
                            text(title)
                                .key("session-history-session")
                                .mt(2.0)
                                .max_w(360.0)
                                .truncate()
                                .help_when_truncated(s.history_thread().title.clone())
                                .font(style(11.0, 400.0))
                                .color(ink("#71717a")),
                        ),
                ),
        )
        .child(
            rune::el()
                .key("session-history-close")
                .role("button")
                .focusable(true)
                .label("Close")
                .size(28.0, 28.0)
                .center()
                .radius(6.0)
                .hover(rgba(1.0, 1.0, 1.0, 0.05))
                .hover_group()
                .on_press(|s: &mut S| close_history(s.history_mut()))
                .child({
                    let mut stack = rune::el().size(16.0, 16.0).inert().child(
                        rune::el().size(16.0, 16.0).inert().shape(crate::lucide_x(
                            16.0,
                            2.0,
                            ink("#a1a1aa"),
                        )),
                    );
                    stack = stack.child(
                        rune::el()
                            .size(16.0, 16.0)
                            .absolute(0.0, 0.0)
                            .inert()
                            .group_opacity(0.0, 1.0)
                            .shape(crate::lucide_x(16.0, 2.0, ink("#e4e4e7"))),
                    );
                    stack
                }),
        );

    let mut tabs = row()
        .key("session-history-tabs")
        .w_full()
        .items_center()
        .gap(4.0)
        .px(16.0)
        .pt(12.0)
        .pb(8.0);
    for tab in [HistoryTab::Fork, HistoryTab::Checkpoints] {
        let active = state.tab == tab;
        tabs = tabs.child(
            row()
                .key(format!("session-history-tab-{:?}", tab).to_lowercase())
                .role("tab")
                .focusable(true)
                .focus_selected(active)
                .label(tab.label())
                .items_center()
                .h(28.0)
                .px(10.0)
                .radius(7.0)
                .border(1.0, ink(if active { "#ffffff24" } else { "#00000000" }))
                .fill(rgba(1.0, 1.0, 1.0, if active { 0.08 } else { 0.0 }))
                .hover(rgba(1.0, 1.0, 1.0, 0.05))
                .hover_group()
                .on_press(move |s: &mut S| set_tab(s.history_mut(), tab))
                .child(
                    text(tab.label().to_string())
                        .font(style(12.0, if active { 550.0 } else { 450.0 }))
                        .color(ink(if active { "#e4e4e7" } else { "#a1a1aa" })),
                ),
        );
    }

    let body = match state.tab {
        HistoryTab::Fork => fork_body::<S>(s, &rows, card_h),
        HistoryTab::Checkpoints => checkpoints_body::<S>(s),
    };

    let card = col()
        .key("session-history-card")
        .w(card_w)
        .h(card_h)
        .radius(16.0)
        .fill(ink("#09090b"))
        .border(1.0, ink("#262626"))
        .border_layout()
        .clip_rounded(16.0)
        .box_shadow(rune::Shadow {
            x: 0.0,
            y: 25.0,
            blur: 50.0,
            spread: -12.0,
            color: rgba(0.0, 0.0, 0.0, 0.5),
            inset: false,
        })
        .hover_motion_within(crate::motion::HOVER, crate::motion::HOVER)
        .modal(true, |s: &mut S| close_history(s.history_mut()))
        .transition(crate::motion::modal_enter())
        .child(head)
        .child(tabs)
        .child(body);

    let backdrop = rune::el()
        .key("session-history-backdrop")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(rgba(0.0, 0.0, 0.0, 0.70))
        .backdrop_blur(12.0)
        .transition(crate::motion::backdrop_enter());

    rune::el()
        .key("session-history-overlay")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .px(16.0)
        .py(16.0)
        .child(backdrop)
        .child(card)
}

fn fork_body<S: SessionHistoryHost>(s: &S, rows: &[(String, String, String)], card_h: f32) -> El {
    let state = s.history();
    let thread = s.history_thread();
    let matches = filtered_forks(rows, &state.query.text);
    let selected = state.selected.min(matches.len().saturating_sub(1));
    let busy = thread.fork_busy.clone();
    let mut body = col()
        .key("session-history-fork")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(0.0);
    body = body.child(
        col()
            .key("session-history-search-pad")
            .w_full()
            .px(16.0)
            .pb(8.0)
            .child(
                row()
                    .key("session-history-search")
                    .w_full()
                    .items_center()
                    .gap(9.0)
                    .h(38.0)
                    .px(10.0)
                    .radius(9.0)
                    .fill(rgba(1.0, 1.0, 1.0, 0.035))
                    .border(1.0, rgba(1.0, 1.0, 1.0, 0.08))
                    .border_layout()
                    .child(
                        rune::el()
                            .key("session-history-search-icon")
                            .size(13.0, 13.0)
                            .inert()
                            .shape(crate::rune_canvas::search_icon(ink("#71717a"))),
                    )
                    .child(
                        text_input(&state.query, style(13.0, 400.0))
                            .key("session-history-query")
                            .label("Search prompts")
                            .single_line()
                            .grow(1.0)
                            .min_w(0.0)
                            .h(20.0)
                            .placeholder("Search prompts…", ink("#52525b"))
                            .caret(ink("#f2f2f4"), crate::motion::TEXT_SELECTION)
                            .on_edit(|s: &mut S| {
                                let history = s.history_mut();
                                history.selected = 0;
                                &mut history.query
                            }),
                    )
                    .child(
                        text("Esc".to_string())
                            .font(style(9.5, 500.0))
                            .color(ink("#71717a")),
                    ),
            ),
    );
    if let Some(error) = &thread.fork_error {
        body = body.child(
            col()
                .key("session-history-fork-error-pad")
                .w_full()
                .px(16.0)
                .pb(8.0)
                .child(
                    text(error.clone())
                        .key("session-history-fork-error")
                        .w_full()
                        .radius(9.0)
                        .border(1.0, rgba(239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.25))
                        .border_layout()
                        .fill(rgba(239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.07))
                        .px(10.0)
                        .py(7.0)
                        .wrap()
                        .font(style(11.5, 400.0))
                        .color(ink("#fca5a5")),
                ),
        );
    }
    let mut list = col()
        .key("session-history-fork-list")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .scroll_edge_fade(18.0)
        .px(8.0)
        .pb(12.0)
        .gap(1.0);
    if matches.is_empty() {
        list = list.child(
            col()
                .key("session-history-fork-empty")
                .w_full()
                .items_center()
                .justify_center()
                .py(48.0)
                .child(
                    text(
                        if rows.is_empty() {
                            "No prompts yet. Send a message first."
                        } else {
                            "No matching prompts."
                        }
                        .to_string(),
                    )
                    .font(style(12.0, 400.0))
                    .color(ink("#52525b")),
                ),
        );
    } else {
        for (index, (key, preview, stamp)) in matches.iter().enumerate() {
            let active = index == selected;
            let is_busy = busy.as_deref() == Some(key.as_str());
            let key = key.clone();
            let press_key = key.clone();
            list = list.child(
                row()
                    .key(format!("history-fork-row-{key}"))
                    .role("option")
                    .label(preview.clone())
                    .focusable(true)
                    .focus_selected(active)
                    .help_when_truncated(preview.clone())
                    .w_full()
                    .h(42.0)
                    .items_center()
                    .gap(10.0)
                    .px(10.0)
                    .radius(8.0)
                    .fill(if active {
                        rgba(1.0, 1.0, 1.0, 0.09)
                    } else {
                        rgba(0.0, 0.0, 0.0, 0.0)
                    })
                    .hover(rgba(1.0, 1.0, 1.0, 0.05))
                    .hover_group()
                    .disabled(is_busy)
                    .on_press(move |s: &mut S| run_fork(s, press_key.clone()))
                    .child(
                        text(preview.clone())
                            .key(format!("history-fork-text-{key}"))
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate()
                            .font(style(12.5, 400.0))
                            .color(ink("#e4e4e7")),
                    )
                    .child(
                        text(if is_busy {
                            "Forking…".to_string()
                        } else {
                            stamp.clone()
                        })
                        .key(format!("history-fork-stamp-{key}"))
                        .font(style(10.5, 400.0))
                        .color(ink("#71717a")),
                    ),
            );
        }
    }
    body = body.child(list);
    if matches.len() > 1 {
        body = body.child(
            text("The new chat keeps the history above this prompt; the prompt returns to its composer.".to_string())
                .key("session-history-fork-hint")
                .w_full()
                .px(18.0)
                .pb(14.0)
                .font(style(10.5, 400.0))
                .color(ink("#52525b")),
        );
    }
    // Keep the body bounded even before the first row measures.
    body.max_h((card_h - 150.0).max(120.0))
}

fn checkpoints_body<S: SessionHistoryHost>(s: &S) -> El {
    let state = s.history();
    if state.checkpoints_loading && state.groups.is_empty() {
        return col()
            .key("session-history-checkpoints")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .items_center()
            .justify_center()
            .child(
                text("Loading snapshots…".to_string())
                    .font(style(12.0, 400.0))
                    .color(ink("#71717a")),
            );
    }
    let mut body = col()
        .key("session-history-checkpoints")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .px(16.0)
        .pb(16.0)
        .gap(8.0);
    if let Some(error) = &state.checkpoints_error {
        body = body.child(
            text(error.clone())
                .key("session-history-checkpoints-error")
                .w_full()
                .radius(9.0)
                .border(1.0, rgba(239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.25))
                .border_layout()
                .fill(rgba(239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.07))
                .px(10.0)
                .py(7.0)
                .wrap()
                .font(style(11.5, 400.0))
                .color(ink("#fca5a5")),
        );
    }
    if let Some(notice) = &state.checkpoints_notice {
        body = body.child(
            text(notice.clone())
                .key("session-history-checkpoints-notice")
                .w_full()
                .radius(9.0)
                .border(1.0, rgba(1.0, 1.0, 1.0, 0.10))
                .border_layout()
                .fill(rgba(1.0, 1.0, 1.0, 0.04))
                .px(10.0)
                .py(7.0)
                .wrap()
                .font(style(11.5, 400.0))
                .color(ink("#d4d4d8")),
        );
    }
    if state.groups.is_empty() {
        body = body.child(
            text("No snapshots yet. Snapshots are captured automatically when the agent writes files.".to_string())
                .key("session-history-checkpoints-empty")
                .w_full()
                .py(48.0)
                .wrap()
                .font(style(12.0, 400.0))
                .color(ink("#52525b")),
        );
    }
    for group in &state.groups {
        let run = group.run_id.clone();
        let restoring = state.restoring.as_deref() == Some(group.run_id.as_str());
        let confirming = state.confirm_restore.as_deref() == Some(group.run_id.as_str());
        let mut card = col()
            .key(format!("history-checkpoint-{}", group.run_id))
            .w_full()
            .gap(4.0)
            .radius(10.0)
            .fill(rgba(1.0, 1.0, 1.0, 0.03))
            .border(1.0, rgba(1.0, 1.0, 1.0, 0.08))
            .border_layout()
            .px(12.0)
            .py(10.0)
            .child(
                row()
                    .w_full()
                    .items_center()
                    .gap(10.0)
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .child(
                                text(snapshot_time(group.created_at))
                                    .key(format!("history-checkpoint-time-{}", group.run_id))
                                    .font(style(12.5, 500.0))
                                    .color(ink("#e4e4e7")),
                            )
                            .child(
                                text(format!(
                                    "{} file{} · {}",
                                    group.files.len(),
                                    if group.files.len() == 1 { "" } else { "s" },
                                    file_size(group.total_size)
                                ))
                                .key(format!("history-checkpoint-meta-{}", group.run_id))
                                .font(style(10.5, 400.0))
                                .color(ink("#71717a")),
                            ),
                    )
                    .child(if restoring {
                        text("Restoring…".to_string())
                            .key(format!("history-checkpoint-restoring-{}", group.run_id))
                            .font(style(10.5, 500.0))
                            .color(ink("#a1a1aa"))
                    } else if confirming {
                        row()
                            .items_center()
                            .gap(4.0)
                            .child(
                                text("Cancel".to_string())
                                    .key(format!("history-checkpoint-cancel-{}", group.run_id))
                                    .role("button")
                                    .focusable(true)
                                    .label("Cancel restore")
                                    .h(24.0)
                                    .px(8.0)
                                    .radius(6.0)
                                    .center()
                                    .hover(rgba(1.0, 1.0, 1.0, 0.06))
                                    .on_press(|s: &mut S| cancel_restore(s.history_mut()))
                                    .font(style(10.0, 500.0))
                                    .color(ink("#a1a1aa")),
                            )
                            .child(
                                text("Confirm".to_string())
                                    .key(format!("history-checkpoint-confirm-{}", group.run_id))
                                    .role("button")
                                    .focusable(true)
                                    .label("Confirm restore")
                                    .h(24.0)
                                    .px(9.0)
                                    .radius(6.0)
                                    .center()
                                    .fill(ink("#f4f4f5"))
                                    .on_press(move |s: &mut S| arm_restore(s.history_mut(), &run))
                                    .font(style(10.0, 600.0))
                                    .color(ink("#0a0a0d")),
                            )
                    } else {
                        text("Restore".to_string())
                            .key(format!("history-checkpoint-restore-{}", group.run_id))
                            .role("button")
                            .focusable(true)
                            .label("Restore checkpoint")
                            .h(24.0)
                            .px(9.0)
                            .radius(6.0)
                            .center()
                            .border(1.0, rgba(1.0, 1.0, 1.0, 0.10))
                            .border_layout()
                            .fill(rgba(1.0, 1.0, 1.0, 0.035))
                            .hover(rgba(1.0, 1.0, 1.0, 0.09))
                            .on_press(move |s: &mut S| arm_restore(s.history_mut(), &run))
                            .font(style(10.0, 600.0))
                            .color(ink("#d4d4d8"))
                    }),
            );
        for file in group.files.iter().take(3) {
            card = card.child(
                text(file.path.clone())
                    .key(format!(
                        "history-checkpoint-file-{}-{}",
                        group.run_id, file.path
                    ))
                    .w_full()
                    .truncate()
                    .help_when_truncated(file.path.clone())
                    .font({
                        let mut style = TextStyle::new(10.0, 400.0).mono();
                        style.line_height = 14.0;
                        style
                    })
                    .color(ink("#71717a")),
            );
        }
        if group.files.len() > 3 {
            card = card.child(
                text(format!("+{} more…", group.files.len() - 3))
                    .key(format!("history-checkpoint-more-{}", group.run_id))
                    .font(style(10.0, 400.0))
                    .color(ink("#52525b")),
            );
        }
        body = body.child(card);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Cx, Env, Runtime};

    struct Host {
        history: SessionHistoryState,
        thread: RuneTranscriptState,
    }

    impl SessionHistoryHost for Host {
        fn history(&self) -> &SessionHistoryState {
            &self.history
        }
        fn history_mut(&mut self) -> &mut SessionHistoryState {
            &mut self.history
        }
        fn history_thread(&self) -> &RuneTranscriptState {
            &self.thread
        }
        fn history_thread_mut(&mut self) -> &mut RuneTranscriptState {
            &mut self.thread
        }
    }

    fn host() -> Host {
        let mut thread = RuneTranscriptState::empty_home();
        thread.title = "Login flow".to_string();
        thread.workspace_id = "ws-harness".to_string();
        thread.chat_id = "chat-1".to_string();
        thread.chat_ready = true;
        thread.rows = vec![
            crate::rune_transcript::RowData {
                key: "m1".to_string(),
                role: "user",
                body: "First prompt".to_string(),
                at: "2026-11-09T10:00:00Z".to_string(),
                ..Default::default()
            },
            crate::rune_transcript::RowData {
                key: "m2".to_string(),
                role: "agent",
                body: "First answer".to_string(),
                at: "2026-11-09T10:00:05Z".to_string(),
                ..Default::default()
            },
            crate::rune_transcript::RowData {
                key: "m3".to_string(),
                role: "user",
                body: "Second prompt".to_string(),
                at: "2026-11-09T10:01:00Z".to_string(),
                ..Default::default()
            },
        ];
        Host {
            history: SessionHistoryState {
                open: true,
                tab: HistoryTab::Fork,
                query: rune::TextEdit::new(""),
                ..Default::default()
            },
            thread,
        }
    }

    fn view(s: &Host, _: &mut Cx<Host>) -> El {
        history_overlay::<Host>(s, 1280.0, 900.0)
    }

    #[test]
    fn fork_rows_are_newest_first_and_skip_agents() {
        let rows = fork_rows(&host().thread.rows);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].1, "Second prompt");
        assert_eq!(rows[1].1, "First prompt");
    }

    #[test]
    fn fork_search_filters_case_insensitively() {
        let rows = fork_rows(&host().thread.rows);
        let matches = filtered_forks(&rows, "FIRST");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].1, "First prompt");
        assert!(filtered_forks(&rows, "missing").is_empty());
    }

    #[test]
    fn fork_modal_lists_prompts_and_switches_to_checkpoints() {
        let mut h = host();
        h.history.groups = vec![SnapshotGroup {
            run_id: "run-1".to_string(),
            created_at: 1_760_000_000,
            files: vec![SnapshotFile {
                path: "src/lib.rs".to_string(),
                size: 2048,
            }],
            total_size: 2048,
        }];
        h.history.checkpoints_loaded = true;
        let env = Env::new(true, 1.0);
        let mut rt = Runtime::new(h, view, (1280.0, 900.0), env);
        rt.frame(0.0);
        assert!(rt.find("session-history-card").is_some());
        assert!(rt.find("history-fork-row-m3").is_some());
        assert!(rt.find("history-fork-row-m2").is_none());
        let (x, y) = rt.find("session-history-tab-checkpoints").unwrap();
        rt.pointer_down(x + 4.0, y + 4.0);
        rt.pointer_up(x + 4.0, y + 4.0);
        rt.frame(0.0);
        assert!(rt.find("history-checkpoint-run-1").is_some());
    }

    #[test]
    fn queue_payload_parses_and_keeps_order() {
        let value = serde_json::json!({
            "steering": 2,
            "follow_up": 1,
            "items": [
                {"kind": "steering", "text": "first"},
                {"kind": "steering", "text": "second"},
                {"kind": "follow_up", "text": "later"}
            ]
        });
        let items = parse_queue(&value);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].text, "first");
        assert_eq!(items[2].kind, "follow_up");
    }

    #[test]
    fn queue_panel_only_mounts_with_content() {
        let mut thread = RuneTranscriptState::empty_home();
        assert!(queue_panel(&thread).is_none());
        thread.queue.items.push(QueueItem {
            kind: "steering".to_string(),
            text: "go on".to_string(),
            id: String::new(),
            delivery: "steer".to_string(),
        });
        assert!(queue_panel(&thread).is_some());
    }

    #[test]
    fn history_keys_navigate_and_close() {
        let h = host();
        let env = Env::new(true, 1.0);
        let mut rt = Runtime::new(
            h,
            |s: &Host, cx: &mut Cx<Host>| {
                let _ = cx;
                history_overlay::<Host>(s, 1280.0, 900.0)
            },
            (1280.0, 900.0),
            env,
        );
        rt.frame(0.0);
        rt.update(|s, tx| {
            s.history_mut().selected = 0;
            assert!(handle_key(
                s,
                &rune::KeyEvent {
                    key: rune::Key::Down,
                    mods: rune::Mods::default(),
                },
                tx,
            ));
            assert_eq!(s.history().selected, 1, "the key moves the highlight");
        });
        assert_eq!(rt.state.history.selected, 1, "update commits the state");
        rt.update(|s, tx| {
            assert!(handle_key(
                s,
                &rune::KeyEvent {
                    key: rune::Key::Escape,
                    mods: rune::Mods::default(),
                },
                tx,
            ));
        });
        rt.frame(0.0);
        assert!(!rt.state.history.open);
    }

    #[test]
    fn checkpoint_time_formats_without_panicking_on_bad_input() {
        assert!(!snapshot_time(1_760_000_000).is_empty());
        assert_eq!(snapshot_time(i64::MIN), "");
    }

    #[test]
    fn restore_is_two_step() {
        let mut state = SessionHistoryState {
            endpoint: Some(("127.0.0.1".to_string(), 8124, "chat-1".to_string())),
            ..Default::default()
        };
        arm_restore(&mut state, "run-1");
        assert_eq!(state.confirm_restore.as_deref(), Some("run-1"));
        assert!(state.restoring.is_none());
        cancel_restore(&mut state);
        assert!(state.confirm_restore.is_none());
    }
}
