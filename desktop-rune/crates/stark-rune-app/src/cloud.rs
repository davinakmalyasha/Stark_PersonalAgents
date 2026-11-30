//! Cloud runs — port of `CloudRuns.tsx` + `services/api/cloud.ts` (plus the
//! workspace/chat pickers from `workspace.ts` / `chat.ts`).
//!
//! Contract:
//! - `GET /api/runs/active` → `{running, workspace_path, chat_id,
//!   started_at}` (the live dot; pre-existing Rune behavior, kept).
//! - `GET /api/cloud/status` → `{origin, cap, configured, cloud_host,
//!   runs:[{running, chat_id, workspace_path, started_at}]}`.
//! - `GET /api/cloud/handoffs` → `{handoffs:[...]}`.
//! - `GET /api/workspaces` → `{workspaces:[{id, name}]}`; then per workspace
//!   `GET /api/workspaces/{id}/chats` → `{chats:[{id, title}]}` (failures
//!   resolve `[]`, like `fetchChats`' catch).
//! - `POST /api/cloud/send {workspace_id, chat_id?, task?}` → `{handoff}`.
//!
//! The send button is an explicit press (user go-ahead at press time, like
//! composer send). Everything else is read-only; failures keep last state
//! (`catch {}` in `refresh`). Auto-refresh every 10s (`CloudRuns` interval).

use crate::keys::EnterPress;
use rune::{col, row, text, text_input, El, TextEdit};

fn ink(hex: &'static str) -> rune::Color {
    rune::color::hex(hex).unwrap_or(rune::Color::BLACK)
}

/// One active run, mirroring `ActiveRun` (`GET /api/runs/active`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CloudActive {
    pub running: bool,
    pub workspace_path: String,
    pub chat_id: String,
    pub started_at: String,
}

impl CloudActive {
    pub fn from_json(v: &serde_json::Value) -> Self {
        let str_of = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        Self {
            running: v.get("running").and_then(|x| x.as_bool()).unwrap_or(false),
            workspace_path: str_of("workspace_path"),
            chat_id: str_of("chat_id"),
            started_at: str_of("started_at"),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn fetch(host: &str, port: u16) -> Result<Self, String> {
        let v = crate::transport::get_json(host, port, "/api/runs/active")?;
        Ok(Self::from_json(&v))
    }
}

/// One run inside `GET /api/cloud/status` (`CloudRun`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CloudRun {
    pub running: bool,
    pub chat_id: String,
    pub workspace_path: String,
    pub started_at: String,
}

impl CloudRun {
    pub fn from_json(v: &serde_json::Value) -> Self {
        let str_of = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        Self {
            running: v.get("running").and_then(|x| x.as_bool()).unwrap_or(false),
            chat_id: str_of("chat_id"),
            workspace_path: str_of("workspace_path"),
            started_at: str_of("started_at"),
        }
    }
}

/// `GET /api/cloud/status` (`CloudStatus`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CloudStatus {
    pub origin: String,
    pub cap: i64,
    pub configured: bool,
    pub cloud_host: String,
    pub has_token: bool,
    pub source: String,
    pub url: String,
    pub runs: Vec<CloudRun>,
    pub remote_ok: bool,
    pub remote_origin: String,
    pub remote_cap: i64,
    pub remote_runs: Vec<CloudRun>,
    pub remote_error: String,
}

impl CloudStatus {
    pub fn from_json(v: &serde_json::Value) -> Self {
        Self {
            origin: v
                .get("origin")
                .and_then(|x| x.as_str())
                .unwrap_or("local")
                .to_string(),
            cap: v.get("cap").and_then(|x| x.as_i64()).unwrap_or(10),
            configured: v
                .get("configured")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            cloud_host: v
                .get("cloud_host")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            has_token: v
                .get("has_token")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            source: v
                .get("source")
                .and_then(|x| x.as_str())
                .unwrap_or("none")
                .to_string(),
            url: v
                .get("url")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            runs: v
                .get("runs")
                .and_then(|x| x.as_array())
                .map(|a| a.iter().map(CloudRun::from_json).collect())
                .unwrap_or_default(),
            remote_ok: v
                .get("remote")
                .and_then(|remote| remote.get("ok"))
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            remote_origin: v
                .get("remote")
                .and_then(|remote| remote.get("origin"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            remote_cap: v
                .get("remote")
                .and_then(|remote| remote.get("cap"))
                .and_then(|x| x.as_i64())
                .unwrap_or(0),
            remote_runs: v
                .get("remote")
                .and_then(|remote| remote.get("runs"))
                .and_then(|x| x.as_array())
                .map(|a| a.iter().map(CloudRun::from_json).collect())
                .unwrap_or_default(),
            remote_error: v
                .get("remote")
                .and_then(|remote| remote.get("error"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
        }
    }
}

/// One handoff (`CloudHandoff`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CloudHandoff {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub chat_id: String,
    pub group_id: String,
    pub workspace_id: String,
    pub branch: String,
    pub task: String,
    pub status: String,
    pub origin: String,
    pub package: String,
    pub error: String,
    pub note: String,
    pub remote_id: String,
    pub remote_status: String,
    pub run_id: String,
    pub run_error: String,
    pub chats: usize,
    pub start: bool,
    pub workspace_mode: String,
    pub updated: String,
}

impl CloudHandoff {
    pub fn from_json(v: &serde_json::Value) -> Self {
        let str_of = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        Self {
            id: str_of("id"),
            kind: {
                let kind = str_of("kind");
                if kind.is_empty() {
                    if !str_of("group_id").is_empty() {
                        "group".to_string()
                    } else if !str_of("chat_id").is_empty() {
                        "chat".to_string()
                    } else {
                        "workspace".to_string()
                    }
                } else {
                    kind
                }
            },
            title: str_of("title"),
            chat_id: str_of("chat_id"),
            group_id: str_of("group_id"),
            workspace_id: str_of("workspace_id"),
            branch: str_of("branch"),
            task: str_of("task"),
            status: str_of("status"),
            origin: str_of("origin"),
            package: str_of("package"),
            error: str_of("error"),
            note: str_of("note"),
            remote_id: str_of("remote_id"),
            remote_status: str_of("remote_status"),
            run_id: str_of("run_id"),
            run_error: str_of("run_error"),
            chats: v.get("chats").and_then(|x| x.as_u64()).unwrap_or(0) as usize,
            start: v.get("start").and_then(|x| x.as_bool()).unwrap_or(false),
            workspace_mode: str_of("workspace_mode"),
            updated: str_of("updated_at"),
        }
    }

    /// Chip colors (`statusColor`): sent/received emerald, staged sky,
    /// failed red, everything else zinc.
    pub fn chip(&self) -> (&'static str, &'static str) {
        match self.status.as_str() {
            "received" | "sent" => ("#064e3b55", "#6ee7b7"),
            "staged" => ("#0c4a6e55", "#7dd3fc"),
            "queued" | "packaging" | "sending" => ("#78350f55", "#fcd34d"),
            "failed" => ("#7f1d1d55", "#fca5a5"),
            _ => ("#27272a", "#d4d4d8"),
        }
    }

    pub fn label(&self) -> String {
        if !self.title.is_empty() {
            self.title.clone()
        } else if !self.chat_id.is_empty() {
            self.chat_id.chars().take(10).collect()
        } else if !self.group_id.is_empty() {
            self.group_id.clone()
        } else {
            self.workspace_id.clone()
        }
    }
}

/// Group project picker entry.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GroupEntry {
    pub id: String,
    pub title: String,
    pub status: String,
    pub workspace_path: String,
    pub active_item: String,
}

impl GroupEntry {
    pub fn from_json(v: &serde_json::Value) -> Self {
        Self {
            id: v
                .get("id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            title: v
                .get("title")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            status: v
                .get("status")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            workspace_path: v
                .get("workspace_path")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            active_item: v
                .get("active_item")
                .and_then(|item| item.get("title"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CloudKind {
    #[default]
    Chat,
    Group,
}

/// Where a handoff should open after switching to the cloud backend.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CloudOpen {
    pub kind: String,
    pub workspace_id: String,
    pub chat_id: String,
    pub group_id: String,
}

impl CloudOpen {
    pub fn for_handoff(handoff: &CloudHandoff) -> Self {
        Self {
            kind: handoff.kind.clone(),
            workspace_id: handoff.workspace_id.clone(),
            chat_id: handoff.chat_id.clone(),
            group_id: handoff.group_id.clone(),
        }
    }
}

/// The loopback connection details returned by `/api/cloud/connect`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CloudConnect {
    pub url: String,
    pub host: String,
    pub port: u16,
    pub token: String,
    pub source: String,
}

impl CloudConnect {
    pub fn from_json(v: &serde_json::Value) -> Self {
        let target = v.get("target").unwrap_or(v);
        Self {
            url: target
                .get("url")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            host: target
                .get("host")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            port: target.get("port").and_then(|x| x.as_u64()).unwrap_or(8124) as u16,
            token: target
                .get("token")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            source: target
                .get("source")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
        }
    }
}

/// Workspace picker entry (`WorkspaceInfo` id+name subset).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WorkspaceEntry {
    pub id: String,
    pub name: String,
}

/// Chat picker entry (`ChatSummary` id+title subset).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChatEntry {
    pub id: String,
    pub title: String,
}

/// One board snapshot: status + handoffs + picker data. Chats belong to
/// `chats_for` (the selected workspace at fetch time); a late selection
/// change discards them instead of showing another workspace's chats.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CloudBoard {
    pub status: Option<CloudStatus>,
    pub handoffs: Vec<CloudHandoff>,
    pub workspaces: Vec<WorkspaceEntry>,
    pub chats: Vec<ChatEntry>,
    pub chats_for: String,
    pub groups: Vec<GroupEntry>,
}

/// Worker messages share one inbox.
#[derive(Debug)]
pub enum CloudMsg {
    Active(Result<CloudActive, String>),
    Board(Result<CloudBoard, String>),
    Sent(Result<CloudHandoff, String>),
    Connected(Result<CloudConnect, String>, CloudOpen),
    Retried(Result<CloudHandoff, String>),
    Config(Result<serde_json::Value, String>),
    Tested(Result<serde_json::Value, String>),
}

pub struct CloudState {
    pub host: String,
    pub port: u16,
    pub active: Option<CloudActive>,
    pub status: Option<CloudStatus>,
    pub handoffs: Vec<CloudHandoff>,
    pub workspaces: Vec<WorkspaceEntry>,
    pub chats: Vec<ChatEntry>,
    pub chats_for: String,
    pub groups: Vec<GroupEntry>,
    pub workspace_id: String,
    pub chat_id: String,
    pub group_id: String,
    pub kind: CloudKind,
    pub task_edit: TextEdit,
    pub start_after: bool,
    pub notice: Option<String>,
    pub loading: bool,
    pub board_loading: bool,
    pub sending: bool,
    pub error: Option<String>,
    pub last_ok: f64,
    pub auto: bool,
    pub settings_open: bool,
    pub url_edit: TextEdit,
    pub token_edit: TextEdit,
    pub testing: bool,
    pub config_note: Option<String>,
    pub config_error: Option<String>,
    pub retrying: Option<String>,
    pub pending_connect: Option<(CloudConnect, CloudOpen)>,
    pub requested_open: Option<CloudOpen>,
    pub inbox: Option<std::sync::mpsc::Receiver<CloudMsg>>,
    agent_tx: Option<std::sync::mpsc::Sender<CloudMsg>>,
}

impl std::fmt::Debug for CloudState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudState")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("active", &self.active)
            .field("handoffs", &self.handoffs.len())
            .field("workspaces", &self.workspaces.len())
            .field("groups", &self.groups.len())
            .field("loading", &self.loading)
            .field("settings", &self.settings_open)
            .field("error", &self.error)
            .finish()
    }
}

impl Clone for CloudState {
    fn clone(&self) -> Self {
        Self {
            host: self.host.clone(),
            port: self.port,
            active: self.active.clone(),
            status: self.status.clone(),
            handoffs: self.handoffs.clone(),
            workspaces: self.workspaces.clone(),
            chats: self.chats.clone(),
            chats_for: self.chats_for.clone(),
            groups: self.groups.clone(),
            workspace_id: self.workspace_id.clone(),
            chat_id: self.chat_id.clone(),
            group_id: self.group_id.clone(),
            kind: self.kind,
            task_edit: self.task_edit.clone(),
            start_after: self.start_after,
            notice: self.notice.clone(),
            loading: self.loading,
            board_loading: self.board_loading,
            sending: self.sending,
            error: self.error.clone(),
            last_ok: self.last_ok,
            auto: self.auto,
            settings_open: self.settings_open,
            url_edit: self.url_edit.clone(),
            token_edit: self.token_edit.clone(),
            testing: self.testing,
            config_note: self.config_note.clone(),
            config_error: self.config_error.clone(),
            retrying: self.retrying.clone(),
            pending_connect: self.pending_connect.clone(),
            requested_open: self.requested_open.clone(),
            inbox: None,
            agent_tx: None,
        }
    }
}

impl Default for CloudState {
    fn default() -> Self {
        Self {
            host: crate::rune_transcript::api_host(),
            port: crate::rune_transcript::api_port(),
            active: None,
            status: None,
            handoffs: Vec::new(),
            workspaces: Vec::new(),
            chats: Vec::new(),
            chats_for: String::new(),
            groups: Vec::new(),
            workspace_id: String::new(),
            chat_id: String::new(),
            group_id: String::new(),
            kind: CloudKind::Chat,
            task_edit: TextEdit::new(""),
            start_after: true,
            notice: None,
            loading: false,
            board_loading: false,
            sending: false,
            error: None,
            last_ok: 0.0,
            auto: true,
            settings_open: false,
            url_edit: TextEdit::new(""),
            token_edit: TextEdit::new(""),
            testing: false,
            config_note: None,
            config_error: None,
            retrying: None,
            pending_connect: None,
            requested_open: None,
            inbox: None,
            agent_tx: None,
        }
    }
}

/// Host access for the board.
pub trait CloudHost {
    fn cloud_mut(&mut self) -> &mut CloudState;
}

fn sender(s: &mut CloudState) -> std::sync::mpsc::Sender<CloudMsg> {
    if s.inbox.is_none() {
        let (tx, rx) = std::sync::mpsc::channel();
        s.inbox = Some(rx);
        s.agent_tx = Some(tx);
    }
    s.agent_tx.clone().expect("inbox installs a sender")
}

/// Refresh the live `/api/runs/active` dot. No-op while one is in flight;
/// failures surface as an error row, never a stuck spinner.
pub fn refresh_cloud(s: &mut CloudState) {
    if s.loading {
        return;
    }
    s.loading = true;
    s.error = None;
    let tx = sender(s);
    let (host, port) = (s.host.clone(), s.port);
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let result = match crate::transport::fetch_json("/api/runs/active").await {
            Ok(v) => Ok(CloudActive::from_json(&v)),
            Err(e) => Err(e),
        };
        let _ = tx.send(CloudMsg::Active(result));
        let _ = (host, port);
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let _ = tx.send(CloudMsg::Active(CloudActive::fetch(&host, port)));
    });
}

/// Refresh status + handoffs + workspaces + the selected workspace's chats.
/// One worker, sequential reads; any failure keeps last state (the reference UI's
/// `catch {}`), except the status read which must succeed to count.
pub fn refresh_board(s: &mut CloudState) {
    if s.board_loading {
        return;
    }
    s.board_loading = true;
    let tx = sender(s);
    let (host, port) = (s.host.clone(), s.port);
    let ws = s.workspace_id.clone();
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let _ = tx.send(CloudMsg::Board(fetch_board_wasm(&ws).await));
        let _ = (host, port);
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let _ = tx.send(CloudMsg::Board(fetch_board_native(&host, port, &ws)));
    });
}

#[cfg(not(target_arch = "wasm32"))]
fn fetch_board_native(host: &str, port: u16, workspace_id: &str) -> Result<CloudBoard, String> {
    let status = Some(CloudStatus::from_json(&crate::transport::get_json(
        host,
        port,
        "/api/cloud/status",
    )?));
    // Handoffs + pickers are best-effort (`catch → []` on the reference UI side).
    let handoffs = crate::transport::get_json(host, port, "/api/cloud/handoffs")
        .ok()
        .and_then(|v| {
            v.get("handoffs")
                .and_then(|x| x.as_array())
                .map(|a| a.iter().map(CloudHandoff::from_json).collect())
        })
        .unwrap_or_default();
    let workspaces: Vec<WorkspaceEntry> = crate::transport::get_json(host, port, "/api/workspaces")
        .ok()
        .and_then(|v| {
            v.get("workspaces").and_then(|x| x.as_array()).map(|a| {
                a.iter()
                    .map(|w| WorkspaceEntry {
                        id: w
                            .get("id")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string(),
                        name: w
                            .get("name")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string(),
                    })
                    .collect()
            })
        })
        .unwrap_or_default();
    let pick = if workspace_id.trim().is_empty() {
        workspaces.first().map(|w| w.id.clone()).unwrap_or_default()
    } else {
        workspace_id.to_string()
    };
    let chats: Vec<ChatEntry> = if pick.is_empty() {
        Vec::new()
    } else {
        crate::transport::get_json(host, port, &format!("/api/workspaces/{pick}/chats"))
            .ok()
            .and_then(|v| {
                v.get("chats").and_then(|x| x.as_array()).map(|a| {
                    a.iter()
                        .map(|c| ChatEntry {
                            id: c
                                .get("id")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string(),
                            title: c
                                .get("title")
                                .and_then(|x| x.as_str())
                                .filter(|t| !t.is_empty())
                                .unwrap_or("Untitled")
                                .to_string(),
                        })
                        .collect()
                })
            })
            .unwrap_or_default()
    };
    let groups = crate::transport::get_json(host, port, "/api/groups")
        .ok()
        .and_then(|v| {
            v.get("projects")
                .and_then(|x| x.as_array())
                .map(|a| a.iter().map(GroupEntry::from_json).collect::<Vec<_>>())
        })
        .unwrap_or_default();
    Ok(CloudBoard {
        status,
        handoffs,
        workspaces,
        chats,
        chats_for: pick,
        groups,
    })
}

#[cfg(target_arch = "wasm32")]
async fn fetch_board_wasm(workspace_id: &str) -> Result<CloudBoard, String> {
    let status = match crate::transport::fetch_json("/api/cloud/status").await {
        Ok(v) => Some(CloudStatus::from_json(&v)),
        Err(e) => return Err(e),
    };
    let handoffs = crate::transport::fetch_json("/api/cloud/handoffs")
        .await
        .ok()
        .and_then(|v| {
            v.get("handoffs")
                .and_then(|x| x.as_array())
                .map(|a| a.iter().map(CloudHandoff::from_json).collect())
        })
        .unwrap_or_default();
    let workspaces: Vec<WorkspaceEntry> = crate::transport::fetch_json("/api/workspaces")
        .await
        .ok()
        .and_then(|v| {
            v.get("workspaces").and_then(|x| x.as_array()).map(|a| {
                a.iter()
                    .map(|w| WorkspaceEntry {
                        id: w
                            .get("id")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string(),
                        name: w
                            .get("name")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string(),
                    })
                    .collect()
            })
        })
        .unwrap_or_default();
    let pick = if workspace_id.trim().is_empty() {
        workspaces.first().map(|w| w.id.clone()).unwrap_or_default()
    } else {
        workspace_id.to_string()
    };
    let chats: Vec<ChatEntry> = if pick.is_empty() {
        Vec::new()
    } else {
        crate::transport::fetch_json(&format!("/api/workspaces/{pick}/chats"))
            .await
            .ok()
            .and_then(|v| {
                v.get("chats").and_then(|x| x.as_array()).map(|a| {
                    a.iter()
                        .map(|c| ChatEntry {
                            id: c
                                .get("id")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string(),
                            title: c
                                .get("title")
                                .and_then(|x| x.as_str())
                                .filter(|t| !t.is_empty())
                                .unwrap_or("Untitled")
                                .to_string(),
                        })
                        .collect()
                })
            })
            .unwrap_or_default()
    };
    let groups = crate::transport::fetch_json("/api/groups")
        .await
        .ok()
        .and_then(|v| {
            v.get("projects")
                .and_then(|x| x.as_array())
                .map(|a| a.iter().map(GroupEntry::from_json).collect::<Vec<_>>())
        })
        .unwrap_or_default();
    Ok(CloudBoard {
        status,
        handoffs,
        workspaces,
        chats,
        chats_for: pick,
        groups,
    })
}

/// Send the selected workspace/chat + task to the cloud (explicit press).
/// The notice mirrors `handleSend`: `sent` names the branch, `staged` names
/// The carry-over package.
pub fn send_cloud(s: &mut CloudState) {
    let group = s.kind == CloudKind::Group;
    if s.sending
        || (group && s.group_id.trim().is_empty())
        || (!group && s.workspace_id.trim().is_empty())
    {
        return;
    }
    s.sending = true;
    s.notice = None;
    s.error = None;
    let tx = sender(s);
    let (host, port) = (s.host.clone(), s.port);
    let (ws, chat, group_id, task, start) = (
        s.workspace_id.clone(),
        s.chat_id.clone(),
        s.group_id.clone(),
        s.task_edit.text.trim().to_string(),
        s.start_after,
    );
    let body = cloud_send_body(&ws, &chat, &group_id, &task, start, group);
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let result =
            match crate::transport::fetch_send("POST", "/api/cloud/send", Some(&body)).await {
                Err(e) => Err(e),
                Ok(v) => v
                    .get("handoff")
                    .map(CloudHandoff::from_json)
                    .ok_or_else(|| "Cloud send returned no handoff.".to_string()),
            };
        let _ = tx.send(CloudMsg::Sent(result));
        let _ = (host, port);
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let result =
            match crate::transport::send_json(&host, port, "POST", "/api/cloud/send", &body) {
                Err(e) => Err(e),
                Ok(v) => v
                    .get("handoff")
                    .map(CloudHandoff::from_json)
                    .ok_or_else(|| "Cloud send returned no handoff.".to_string()),
            };
        let _ = tx.send(CloudMsg::Sent(result));
    });
}

fn cloud_send_body(
    workspace_id: &str,
    chat_id: &str,
    group_id: &str,
    task: &str,
    start: bool,
    group: bool,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "workspace_id": workspace_id,
        "start": start,
    });
    if group {
        body["group_id"] = serde_json::Value::String(group_id.to_string());
    } else if !chat_id.trim().is_empty() {
        body["chat_id"] = serde_json::Value::String(chat_id.to_string());
    }
    if !task.is_empty() {
        body["task"] = serde_json::Value::String(task.to_string());
    }
    body
}

/// Ask the local server for its cloud connection and queue a backend switch.
/// `pending_connect` is drained by the shell, which owns the server profiles.
pub fn open_on_cloud(s: &mut CloudState, handoff: &CloudHandoff) {
    let open = CloudOpen::for_handoff(handoff);
    if open.kind == "group" && open.group_id.is_empty() {
        s.error = Some("This handoff has no group id.".to_string());
        return;
    }
    if open.kind == "chat" && (open.workspace_id.is_empty() || open.chat_id.is_empty()) {
        s.error = Some("This handoff has no chat id.".to_string());
        return;
    }
    let tx = sender(s);
    let (host, port) = (s.host.clone(), s.port);
    s.notice = Some("Connecting to the cloud backend…".to_string());
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let result = crate::transport::fetch_json("/api/cloud/connect")
            .await
            .map(|value| CloudConnect::from_json(&value));
        let _ = tx.send(CloudMsg::Connected(result, open));
        let _ = (host, port);
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let result = crate::transport::get_json(&host, port, "/api/cloud/connect")
            .map(|value| CloudConnect::from_json(&value));
        let _ = tx.send(CloudMsg::Connected(result, open));
    });
}

pub fn retry_handoff(s: &mut CloudState, id: &str) {
    if s.retrying.as_deref() == Some(id) {
        return;
    }
    s.retrying = Some(id.to_string());
    s.notice = None;
    s.error = None;
    let tx = sender(s);
    let (host, port, id) = (s.host.clone(), s.port, id.to_string());
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let path = format!("/api/cloud/handoffs/{id}/retry");
        let result = crate::transport::fetch_send("POST", &path, Some(&serde_json::json!({})))
            .await
            .map(|value| CloudHandoff::from_json(&value));
        let _ = tx.send(CloudMsg::Retried(result));
        let _ = (host, port);
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let path = format!("/api/cloud/handoffs/{id}/retry");
        let result =
            crate::transport::send_json(&host, port, "POST", &path, &serde_json::json!({}))
                .map(|value| CloudHandoff::from_json(&value));
        let _ = tx.send(CloudMsg::Retried(result));
    });
}

fn panel_queue() -> &'static std::sync::Mutex<Option<(String, String)>> {
    static QUEUE: std::sync::OnceLock<std::sync::Mutex<Option<(String, String)>>> =
        std::sync::OnceLock::new();
    QUEUE.get_or_init(|| std::sync::Mutex::new(None))
}

/// Sidebar/group surfaces ask the shell to open the Cloud panel focused on a
/// chat without taking a dependency on `CloudState`.
pub fn request_cloud_panel(workspace_id: &str, chat_id: &str) {
    *panel_queue()
        .lock()
        .unwrap_or_else(|error| error.into_inner()) =
        Some((workspace_id.to_string(), chat_id.to_string()));
}

pub fn take_panel_request() -> Option<(String, String)> {
    panel_queue()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take()
}

fn group_panel_queue() -> &'static std::sync::Mutex<Option<String>> {
    static QUEUE: std::sync::OnceLock<std::sync::Mutex<Option<String>>> =
        std::sync::OnceLock::new();
    QUEUE.get_or_init(|| std::sync::Mutex::new(None))
}

pub fn request_cloud_group(group_id: &str) {
    *group_panel_queue()
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(group_id.to_string());
}

pub fn take_group_request() -> Option<String> {
    group_panel_queue()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take()
}

pub struct ComposerCloud {
    pub result: Result<(CloudConnect, CloudOpen), String>,
    pub task: String,
    pub workspace_id: String,
    pub chat_id: String,
}

fn composer_queue() -> &'static std::sync::Mutex<Vec<ComposerCloud>> {
    static QUEUE: std::sync::OnceLock<std::sync::Mutex<Vec<ComposerCloud>>> =
        std::sync::OnceLock::new();
    QUEUE.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// Shell drains a cloud send started from the composer.
pub fn take_composer_result() -> Option<ComposerCloud> {
    composer_queue()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .pop()
}

/// Composer "Cloud" target: move this chat to the cloud and start the prompt
/// there. Native only; the shell switches the backend when the package lands.
#[cfg(not(target_arch = "wasm32"))]
pub fn queue_composer_send(
    host: String,
    port: u16,
    workspace_id: String,
    chat_id: String,
    task: String,
) -> bool {
    let queue = composer_queue();
    std::thread::spawn(move || {
        let body = serde_json::json!({
            "workspace_id": workspace_id,
            "chat_id": chat_id,
            "task": task,
            "start": true,
        });
        let result = crate::transport::send_json(&host, port, "POST", "/api/cloud/send", &body)
            .and_then(|value| {
                let mut handoff = value
                    .get("handoff")
                    .map(CloudHandoff::from_json)
                    .ok_or_else(|| "Cloud send returned no handoff.".to_string())?;
                let mut waited = 0;
                while matches!(handoff.status.as_str(), "queued" | "packaging" | "sending") {
                    if waited >= 120 {
                        return Err(
                            "The cloud package is taking too long. Watch it from the Cloud panel."
                                .to_string(),
                        );
                    }
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    waited += 1;
                    handoff = crate::transport::get_json(
                        &host,
                        port,
                        &format!("/api/cloud/handoffs/{}", handoff.id),
                    )
                    .ok()
                    .and_then(|value| value.get("handoff").map(CloudHandoff::from_json))
                    .unwrap_or(handoff);
                }
                if handoff.status == "failed" {
                    return Err(if handoff.error.is_empty() {
                        "Cloud send failed.".to_string()
                    } else {
                        handoff.error
                    });
                }
                if handoff.status == "staged" {
                    return Err(
                        "Cloud is not configured. Add a target in the Cloud panel, then send again."
                            .to_string(),
                    );
                }
                let target = crate::transport::get_json(&host, port, "/api/cloud/connect")
                    .map(|value| CloudConnect::from_json(&value))?;
                Ok((target, CloudOpen::for_handoff(&handoff)))
            });
        queue
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(ComposerCloud {
                result,
                task,
                workspace_id,
                chat_id,
            });
    });
    true
}

pub fn save_cloud_config(s: &mut CloudState) {
    if s.testing {
        return;
    }
    s.testing = true;
    s.config_note = None;
    s.config_error = None;
    let tx = sender(s);
    let (host, port) = (s.host.clone(), s.port);
    let body = serde_json::json!({
        "url": s.url_edit.text.trim(),
        "token": s.token_edit.text.trim(),
    });
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let result =
            match crate::transport::fetch_send("POST", "/api/cloud/config", Some(&body)).await {
                Ok(value) => crate::transport::fetch_json("/api/cloud/status")
                    .await
                    .map(|status| (value, status)),
                Err(error) => Err(error),
            };
        let _ = tx.send(CloudMsg::Config(result.map(|(_, status)| status)));
        let _ = (host, port);
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let result = crate::transport::send_json(&host, port, "POST", "/api/cloud/config", &body)
            .and_then(|_| crate::transport::get_json(&host, port, "/api/cloud/status"));
        let _ = tx.send(CloudMsg::Config(result));
    });
}

pub fn test_cloud_config(s: &mut CloudState) {
    if s.testing {
        return;
    }
    s.testing = true;
    s.config_note = None;
    s.config_error = None;
    let tx = sender(s);
    let (host, port) = (s.host.clone(), s.port);
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let result =
            crate::transport::fetch_send("POST", "/api/cloud/test", Some(&serde_json::json!({})))
                .await;
        let _ = tx.send(CloudMsg::Tested(result));
        let _ = (host, port);
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let result = crate::transport::send_json(
            &host,
            port,
            "POST",
            "/api/cloud/test",
            &serde_json::json!({}),
        );
        let _ = tx.send(CloudMsg::Tested(result));
    });
}

/// Drain the inbox; auto-refresh both feeds at most every 10s.
pub fn poll_cloud_state(s: &mut CloudState, clock: f64) -> bool {
    let mut changed = false;
    while let Some(msg) = s.inbox.as_ref().and_then(|rx| rx.try_recv().ok()) {
        match msg {
            CloudMsg::Active(Ok(active)) => {
                s.active = Some(active);
                s.error = None;
                s.loading = false;
                changed = true;
            }
            CloudMsg::Active(Err(message)) => {
                s.error = Some(message);
                s.loading = false;
                changed = true;
            }
            CloudMsg::Board(Ok(board)) => {
                s.status = board.status;
                s.handoffs = board.handoffs;
                s.workspaces = board.workspaces;
                s.groups = board.groups;
                // Adopt a default workspace like `setWorkspaceId(wsList[0])`,
                // and only take chats that belong to the current selection.
                if s.workspace_id.trim().is_empty() {
                    if let Some(first) = s.workspaces.first() {
                        s.workspace_id = first.id.clone();
                    }
                }
                if s.group_id.trim().is_empty() {
                    if let Some(first) = s.groups.first() {
                        s.group_id = first.id.clone();
                    }
                }
                if board.chats_for == s.workspace_id {
                    s.chats = board.chats;
                    s.chats_for = board.chats_for;
                }
                if let Some(status) = &s.status {
                    if s.url_edit.text.is_empty() && !status.url.is_empty() {
                        s.url_edit = TextEdit::new(status.url.clone());
                    }
                }
                s.board_loading = false;
                s.last_ok = clock;
                changed = true;
            }
            CloudMsg::Board(Err(message)) => {
                s.error = Some(message);
                s.board_loading = false;
                changed = true;
            }
            CloudMsg::Sent(result) => {
                s.sending = false;
                match result {
                    Ok(h) => {
                        s.notice = Some(if h.status == "sent" {
                            format!(
                                "Sent to cloud on {}. Open it on the cloud backend to continue.",
                                h.branch
                            )
                        } else if h.status == "failed" {
                            if h.error.is_empty() {
                                "Cloud send failed.".to_string()
                            } else {
                                h.error.clone()
                            }
                        } else {
                            format!(
                                "Queued as {} ({}). The package is being prepared.",
                                h.branch, h.status
                            )
                        });
                        s.task_edit.text.clear();
                    }
                    Err(message) => {
                        s.notice = Some(message);
                    }
                }
                refresh_board(s);
                changed = true;
            }
            CloudMsg::Connected(Ok(target), open) => {
                s.notice = Some(format!("Connecting to {}…", target.url));
                s.pending_connect = Some((target, open));
                changed = true;
            }
            CloudMsg::Connected(Err(message), _) => {
                s.error = Some(message);
                s.notice = None;
                changed = true;
            }
            CloudMsg::Retried(result) => {
                s.retrying = None;
                match result {
                    Ok(handoff) => {
                        s.notice = Some(format!("Retry: {} ({})", handoff.branch, handoff.status));
                        refresh_board(s);
                    }
                    Err(message) => s.error = Some(message),
                }
                changed = true;
            }
            CloudMsg::Config(Ok(status)) => {
                s.testing = false;
                s.status = Some(CloudStatus::from_json(&status));
                if let Some(status) = &s.status {
                    s.url_edit = TextEdit::new(status.url.clone());
                }
                s.token_edit = TextEdit::new("");
                s.config_note = Some("Cloud target saved.".to_string());
                s.error = None;
                refresh_board(s);
                changed = true;
            }
            CloudMsg::Config(Err(message)) => {
                s.testing = false;
                s.config_error = Some(message);
                changed = true;
            }
            CloudMsg::Tested(Ok(value)) => {
                s.testing = false;
                let health = value.get("health").unwrap_or(&value);
                s.config_note = Some(format!(
                    "Connected to {} ({})",
                    health
                        .get("origin")
                        .and_then(|v| v.as_str())
                        .unwrap_or("cloud"),
                    health
                        .get("build")
                        .and_then(|v| v.as_str())
                        .filter(|build| !build.is_empty())
                        .unwrap_or("no build id")
                ));
                s.config_error = None;
                s.token_edit = TextEdit::new("");
                refresh_board(s);
                changed = true;
            }
            CloudMsg::Tested(Err(message)) => {
                s.testing = false;
                s.config_error = Some(message);
                changed = true;
            }
        }
    }
    let dead = s.inbox.as_ref().is_some_and(|rx| {
        matches!(
            rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        )
    });
    if dead {
        s.inbox = None;
        s.agent_tx = None;
    }
    let in_flight = s
        .handoffs
        .iter()
        .any(|handoff| matches!(handoff.status.as_str(), "queued" | "packaging" | "sending"));
    let refresh_after = if in_flight { 2.0 } else { 10.0 };
    if s.auto && !s.loading && !s.board_loading && clock - s.last_ok > refresh_after {
        s.loading = true;
        s.board_loading = true;
        refresh_cloud(s);
        // `refresh_cloud` returns early on `loading`; call the board worker
        // directly through the shared sender path.
        refresh_board(s);
        changed = true;
    }
    changed
}

impl CloudState {
    /// Shell takes the ready cloud connection and switches the backend.
    pub fn take_pending_connect(&mut self) -> Option<(CloudConnect, CloudOpen)> {
        self.pending_connect.take()
    }

    /// Shell takes an "open here" request after a received handoff click.
    pub fn take_requested_open(&mut self) -> Option<CloudOpen> {
        self.requested_open.take()
    }
}

/// `Nov 9, 14:30` (`formatTime`): absolute, locale-free. Unparseable input
/// passes through (the reference UI returns the raw value).
pub fn format_time(value: &str) -> String {
    if value.trim().is_empty() {
        return "—".to_string();
    }
    let digits: String = value.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() < 12 {
        return value.to_string();
    }
    let part = |from: usize, len: usize| digits[from..from + len].parse::<i64>().unwrap_or(0);
    let (y, mo, d, h, mi) = (part(0, 4), part(4, 2), part(6, 2), part(8, 2), part(10, 2));
    if !(1..=12).contains(&mo) || d == 0 || y == 0 {
        return value.to_string();
    }
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!("{} {d}, {h:02}:{mi:02}", MONTHS[(mo - 1) as usize])
}

fn stat_tile(label: &str, value: String, key: String) -> El {
    col()
        .key(key)
        .grow(1.0)
        .min_w(0.0)
        .gap(1.0)
        .child(
            text(label.to_string())
                .font(rune::tok::TextStyle::new(8.5, 500.0))
                .color(ink("#52525b")),
        )
        .child(
            text(value)
                .font(rune::tok::TextStyle::new(10.5, 500.0).mono())
                .truncate()
                .color(ink("#e4e4e7")),
        )
}

fn picker_label(label: &str) -> El {
    text(label.to_string())
        .font(rune::tok::TextStyle::new(8.5, 600.0))
        .color(ink("#52525b"))
}

fn picker_row(key: String, label: String, selected: bool, caption: String) -> El {
    row()
        .key(key)
        .w_full()
        .items_center()
        .gap(8.0)
        .radius(8.0)
        .px(9.0)
        .py(6.0)
        .fill(ink(if selected { "#ffffff0f" } else { "#00000000" }))
        .border(1.0, ink(if selected { "#ffffff24" } else { "#00000000" }))
        .border_layout()
        .role("button")
        .focusable(true)
        .label(caption)
        .hover(ink("#ffffff0a"))
        .child(rune::el().size(6.0, 6.0).radius(3.0).fill(ink(if selected {
            "#f4f4f5"
        } else {
            "#3f3f46"
        })))
        .child(
            text(label)
                .grow(1.0)
                .min_w(0.0)
                .truncate()
                .font(rune::tok::TextStyle::new(11.0, 400.0))
                .color(ink(if selected { "#e4e4e7" } else { "#a1a1aa" })),
        )
}

/// Full Cloud board: target settings, send form, and handoffs.
/// Stateful pickers use tap rows (Rune has no `<select>`).
pub fn cloud_view<S: CloudHost + 'static>(s: &CloudState) -> El {
    let running = s.active.as_ref().is_some_and(|a| a.running);
    let status_label = match &s.active {
        Some(a) if a.running => "Running",
        Some(_) => "Idle",
        None if s.status.is_some() => "Idle",
        None => "Unknown",
    };
    let detail = match &s.active {
        Some(a) if !a.workspace_path.is_empty() => a.workspace_path.clone(),
        Some(a) if !a.chat_id.is_empty() => format!("chat {}", a.chat_id),
        _ => "No run reported yet".to_string(),
    };
    let refresh_glyph = crate::icons::lucide(
        &["M21 12a9 9 0 1 1-2.64-6.36", "M21 3v6h-6"],
        13.0,
        2.0,
        ink(if s.loading || s.board_loading {
            "#52525b"
        } else {
            "#a1a1aa"
        }),
    );
    let settings_glyph = crate::icons::settings(
        13.0,
        ink(if s.settings_open {
            "#e4e4e7"
        } else {
            "#a1a1aa"
        }),
    );
    let mut body = col()
        .key("cloud-board")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(10.0)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .child(
            row()
                .key("cloud-head")
                .w_full()
                .items_center()
                .gap(7.0)
                .child(
                    text("Cloud".to_string())
                        .key("cloud-title")
                        .font(rune::tok::TextStyle::new(12.5, 650.0))
                        .color(ink("#f4f4f5")),
                )
                .child(
                    rune::el()
                        .key("cloud-head-dot")
                        .size(6.0, 6.0)
                        .radius(3.0)
                        .fill(ink(if running { "#6ee7b7" } else { "#3f3f46" })),
                )
                .child(rune::el().grow(1.0))
                .child(
                    rune::el()
                        .key("cloud-settings-toggle")
                        .role("button")
                        .focusable(true)
                        .label("Cloud target settings")
                        .size(22.0, 22.0)
                        .radius(6.0)
                        .center()
                        .hover(ink("#ffffff10"))
                        .on_press_enter(|s: &mut S| {
                            let c = s.cloud_mut();
                            c.settings_open = !c.settings_open;
                            c.config_error = None;
                            c.config_note = None;
                        })
                        .child(rune::el().size(13.0, 13.0).inert().shape(settings_glyph)),
                )
                .child(
                    rune::el()
                        .key("cloud-refresh")
                        .role("button")
                        .focusable(true)
                        .label("Refresh cloud status")
                        .size(22.0, 22.0)
                        .radius(6.0)
                        .center()
                        .hover(ink("#ffffff10"))
                        .on_press_enter(|s: &mut S| {
                            let c = s.cloud_mut();
                            refresh_cloud(c);
                            refresh_board(c);
                        })
                        .child(rune::el().size(13.0, 13.0).inert().shape(refresh_glyph)),
                ),
        );

    // Live status + this machine.
    {
        let (origin, cap, vps) = match &s.status {
            Some(st) => (
                st.origin.clone(),
                format!("{} / {}", st.runs.len(), st.cap),
                if st.configured {
                    if st.cloud_host.is_empty() {
                        "set".to_string()
                    } else {
                        st.cloud_host.clone()
                    }
                } else {
                    "not set".to_string()
                },
            ),
            None => ("connecting…".to_string(), "—".to_string(), "—".to_string()),
        };
        let mut status = col()
            .key("cloud-status")
            .w_full()
            .gap(10.0)
            .radius(12.0)
            .fill(ink("#ffffff05"))
            .border(1.0, ink("#ffffff10"))
            .px(12.0)
            .py(11.0)
            .child(
                row()
                    .w_full()
                    .items_center()
                    .gap(8.0)
                    .child(
                        rune::el()
                            .key("cloud-dot")
                            .size(7.0, 7.0)
                            .radius(3.5)
                            .fill(ink(if running { "#6ee7b7" } else { "#52525b" })),
                    )
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .gap(1.0)
                            .child(
                                text(status_label.to_string())
                                    .key("cloud-state")
                                    .font(rune::tok::TextStyle::new(11.5, 600.0))
                                    .color(ink("#e4e4e7")),
                            )
                            .child(
                                text(detail)
                                    .key("cloud-detail")
                                    .min_w(0.0)
                                    .truncate()
                                    .font(rune::tok::TextStyle::new(9.5, 400.0))
                                    .color(ink("#71717a")),
                            ),
                    ),
            )
            .child(
                row()
                    .key("cloud-grid")
                    .w_full()
                    .items_center()
                    .gap(8.0)
                    .child(stat_tile("Origin", origin, "cloud-origin".to_string()))
                    .child(stat_tile("Runs", cap, "cloud-running".to_string()))
                    .child(stat_tile("Target", vps, "cloud-vps".to_string())),
            );
        if let Some(st) = &s.status {
            if st.configured {
                status = status.child(
                    text(format!(
                        "{} · token {} · {}",
                        st.url,
                        if st.has_token { "saved" } else { "missing" },
                        st.source
                    ))
                    .key("cloud-target-line")
                    .w_full()
                    .truncate()
                    .font(rune::tok::TextStyle::new(9.0, 400.0).mono())
                    .color(ink("#71717a")),
                );
                if st.remote_ok {
                    status = status.child(
                        text(format!(
                            "Cloud: {} running / {} · {}",
                            st.remote_runs.len(),
                            st.remote_cap,
                            st.remote_origin
                        ))
                        .key("cloud-remote-status")
                        .w_full()
                        .truncate()
                        .font(rune::tok::TextStyle::new(9.5, 500.0))
                        .color(ink("#7dd3fc")),
                    );
                } else if !st.remote_error.is_empty() {
                    status = status.child(
                        text(st.remote_error.clone())
                            .key("cloud-remote-error")
                            .w_full()
                            .wrap()
                            .font(rune::tok::TextStyle::new(9.5, 400.0))
                            .color(ink("#fca5a5")),
                    );
                }
            } else {
                status = status.child(
                    text(
                        "Set a cloud URL and pairing token below. Without one, handoffs stage a package to carry over."
                            .to_string(),
                    )
                    .key("cloud-unconfigured")
                    .font(rune::tok::TextStyle::new(9.5, 400.0))
                    .wrap()
                    .color(ink("#71717a")),
                );
            }
        }
        body = body.child(status);
    }

    if s.settings_open {
        let mut settings = col()
            .key("cloud-settings")
            .w_full()
            .gap(7.0)
            .radius(12.0)
            .fill(ink("#ffffff05"))
            .border(1.0, ink("#ffffff10"))
            .px(12.0)
            .py(11.0)
            .child(
                row()
                    .w_full()
                    .items_center()
                    .gap(6.0)
                    .child(
                        text("Cloud target".to_string())
                            .grow(1.0)
                            .font(rune::tok::TextStyle::new(11.5, 600.0))
                            .color(ink("#e4e4e7")),
                    )
                    .child(
                        rune::el()
                            .size(12.0, 12.0)
                            .inert()
                            .shape(crate::icons::cloud(12.0, ink("#52525b"))),
                    ),
            )
            .child(picker_label("URL"))
            .child(
                text_input(&s.url_edit, rune::tok::TextStyle::new(10.5, 400.0))
                    .key("cloud-url")
                    .label("Cloud URL")
                    .single_line()
                    .w_full()
                    .px(9.0)
                    .py(7.0)
                    .radius(8.0)
                    .fill(ink("#08080a"))
                    .border(1.0, ink("#ffffff14"))
                    .placeholder("http://100.x.x.x:8123", ink("#52525b"))
                    .caret(ink("#f2f2f4"), crate::motion::TEXT_SELECTION)
                    .on_edit(move |s: &mut S| &mut s.cloud_mut().url_edit),
            )
            .child(picker_label("Pairing token"))
            .child(
                text_input(&s.token_edit, rune::tok::TextStyle::new(10.5, 400.0))
                    .key("cloud-token")
                    .label("Cloud pairing token")
                    .single_line()
                    .w_full()
                    .px(9.0)
                    .py(7.0)
                    .radius(8.0)
                    .fill(ink("#08080a"))
                    .border(1.0, ink("#ffffff14"))
                    .placeholder(
                        if s.status.as_ref().is_some_and(|st| st.has_token) {
                            "Token saved — paste a new one to replace"
                        } else {
                            "Paste the VPS pairing token"
                        },
                        ink("#52525b"),
                    )
                    .caret(ink("#f2f2f4"), crate::motion::TEXT_SELECTION)
                    .on_edit(move |s: &mut S| &mut s.cloud_mut().token_edit),
            )
            .child(
                row()
                    .w_full()
                    .items_center()
                    .gap(6.0)
                    .child(
                        text(if s.testing { "Working…" } else { "Save" }.to_string())
                            .key("cloud-config-save")
                            .role("button")
                            .focusable(true)
                            .label("Save cloud target")
                            .h(28.0)
                            .px(11.0)
                            .radius(7.0)
                            .center()
                            .fill(ink("#f4f4f5"))
                            .on_press_enter(|s: &mut S| save_cloud_config(s.cloud_mut()))
                            .font(rune::tok::TextStyle::new(10.0, 600.0))
                            .color(ink("#0a0a0d")),
                    )
                    .child(
                        text("Test".to_string())
                            .key("cloud-config-test")
                            .role("button")
                            .focusable(true)
                            .label("Test cloud connection")
                            .h(28.0)
                            .px(11.0)
                            .radius(7.0)
                            .center()
                            .border(1.0, ink("#ffffff14"))
                            .fill(ink("#ffffff08"))
                            .hover(ink("#ffffff12"))
                            .on_press_enter(|s: &mut S| test_cloud_config(s.cloud_mut()))
                            .font(rune::tok::TextStyle::new(10.0, 550.0))
                            .color(ink("#d4d4d8")),
                    )
                    .child(rune::el().grow(1.0))
                    .child(
                        text(
                            if s.status.as_ref().is_some_and(|st| st.has_token) {
                                "token saved"
                            } else {
                                "token missing"
                            }
                            .to_string(),
                        )
                        .font(rune::tok::TextStyle::new(9.0, 400.0))
                        .color(ink("#52525b")),
                    ),
            );
        if let Some(note) = &s.config_note {
            settings = settings.child(
                text(note.clone())
                    .key("cloud-config-note")
                    .wrap()
                    .font(rune::tok::TextStyle::new(9.5, 400.0))
                    .color(ink("#6ee7b7")),
            );
        }
        if let Some(error) = &s.config_error {
            settings = settings.child(
                text(error.clone())
                    .key("cloud-config-error")
                    .role("alert")
                    .wrap()
                    .font(rune::tok::TextStyle::new(9.5, 400.0))
                    .color(ink("#f87171")),
            );
        }
        settings = settings.child(
            text(
                "The token is stored in .deep_agents/secrets and is only revealed to this machine when opening the cloud backend."
                    .to_string(),
            )
            .wrap()
            .font(rune::tok::TextStyle::new(9.0, 400.0))
            .color(ink("#52525b")),
        );
        body = body.child(settings);
    }

    // Send form.
    {
        let mut send = col()
            .key("cloud-send")
            .w_full()
            .gap(8.0)
            .radius(12.0)
            .fill(ink("#ffffff05"))
            .border(1.0, ink("#ffffff10"))
            .px(12.0)
            .py(11.0)
            .child(
                row()
                    .w_full()
                    .items_center()
                    .gap(6.0)
                    .child(
                        text("Send to cloud".to_string())
                            .key("cloud-send-title")
                            .grow(1.0)
                            .font(rune::tok::TextStyle::new(11.5, 600.0))
                            .color(ink("#e4e4e7")),
                    )
                    .child(
                        rune::el()
                            .size(12.0, 12.0)
                            .inert()
                            .shape(crate::icons::cloud(12.0, ink("#52525b"))),
                    ),
            )
            .child(picker_label("What to move"));
        let chat_selected = s.kind == CloudKind::Chat;
        send = send
            .child(
                picker_row(
                    "cloud-kind-chat".to_string(),
                    "Chat or whole workspace".to_string(),
                    chat_selected,
                    "Send chat or workspace".to_string(),
                )
                .on_press_enter(|s: &mut S| {
                    let c = s.cloud_mut();
                    c.kind = CloudKind::Chat;
                }),
            )
            .child(
                picker_row(
                    "cloud-kind-group".to_string(),
                    "Group project".to_string(),
                    !chat_selected,
                    "Send group project".to_string(),
                )
                .on_press_enter(|s: &mut S| {
                    let c = s.cloud_mut();
                    c.kind = CloudKind::Group;
                }),
            );
        if chat_selected {
            send = send.child(picker_label("Workspace"));
            if s.workspaces.is_empty() {
                send = send.child(
                    text("No workspaces yet.".to_string())
                        .key("cloud-send-nows")
                        .font(rune::tok::TextStyle::new(10.5, 400.0))
                        .color(ink("#52525b")),
                );
            }
            for ws in &s.workspaces {
                let id = ws.id.clone();
                let selected = ws.id == s.workspace_id;
                send = send.child(
                    picker_row(
                        format!("cloud-ws-{id}"),
                        ws.name.clone(),
                        selected,
                        format!("Send from {}", ws.name),
                    )
                    .on_press_enter(move |s: &mut S| {
                        let c = s.cloud_mut();
                        c.workspace_id = id.clone();
                        c.chat_id.clear();
                        refresh_board(c);
                    }),
                );
            }
            send = send.child(picker_label("Chat"));
            let whole = s.chat_id.trim().is_empty();
            send = send.child(
                picker_row(
                    "cloud-chat-whole".to_string(),
                    "Whole workspace".to_string(),
                    whole,
                    "Send whole workspace".to_string(),
                )
                .on_press_enter(move |s: &mut S| {
                    s.cloud_mut().chat_id.clear();
                }),
            );
            for chat in &s.chats {
                let id = chat.id.clone();
                let selected = chat.id == s.chat_id;
                send = send.child(
                    picker_row(
                        format!("cloud-chat-{id}"),
                        chat.title.clone(),
                        selected,
                        format!("Send {}", chat.title),
                    )
                    .on_press_enter(move |s: &mut S| {
                        s.cloud_mut().chat_id = id.clone();
                    }),
                );
            }
        } else {
            send = send.child(picker_label("Group project"));
            if s.groups.is_empty() {
                send = send.child(
                    text("No group projects yet.".to_string())
                        .key("cloud-group-empty")
                        .font(rune::tok::TextStyle::new(10.5, 400.0))
                        .color(ink("#52525b")),
                );
            }
            for group in &s.groups {
                let id = group.id.clone();
                let selected = group.id == s.group_id;
                let caption = if group.active_item.is_empty() {
                    format!("Send {} ({})", group.title, group.status)
                } else {
                    format!("{} is running {}", group.title, group.active_item)
                };
                send = send.child(
                    picker_row(
                        format!("cloud-group-{id}"),
                        format!("{} · {}", group.title, group.status),
                        selected,
                        caption,
                    )
                    .on_press_enter(move |s: &mut S| {
                        s.cloud_mut().group_id = id.clone();
                    }),
                );
            }
            send = send.child(
                text(
                    "The local project pauses after a successful send so it cannot duplicate the cloud work."
                        .to_string(),
                )
                .wrap()
                .font(rune::tok::TextStyle::new(9.0, 400.0))
                .color(ink("#52525b")),
            );
        }
        send = send.child(
            text_input(&s.task_edit, rune::tok::TextStyle::new(11.0, 400.0))
                .key("cloud-task")
                .label("Task for the cloud")
                .w_full()
                .px(9.0)
                .py(7.0)
                .radius(8.0)
                .fill(ink("#08080a"))
                .border(1.0, ink("#ffffff14"))
                .placeholder("What should the cloud finish? (optional)", ink("#52525b"))
                .caret(ink("#f2f2f4"), crate::motion::TEXT_SELECTION)
                .on_edit(move |s: &mut S| &mut s.cloud_mut().task_edit),
        );
        send = send.child(
            row()
                .key("cloud-start-toggle")
                .w_full()
                .items_center()
                .gap(7.0)
                .radius(7.0)
                .px(8.0)
                .py(6.0)
                .hover(ink("#ffffff08"))
                .role("button")
                .focusable(true)
                .label("Start on cloud after import")
                .on_press_enter(|s: &mut S| {
                    let c = s.cloud_mut();
                    c.start_after = !c.start_after;
                })
                .child(
                    rune::el()
                        .size(10.0, 10.0)
                        .radius(5.0)
                        .fill(ink(if s.start_after { "#6ee7b7" } else { "#3f3f46" })),
                )
                .child(
                    text("Start on cloud after import".to_string())
                        .grow(1.0)
                        .font(rune::tok::TextStyle::new(10.0, 500.0))
                        .color(ink(if s.start_after { "#e4e4e7" } else { "#a1a1aa" })),
                )
                .child(
                    text(if s.start_after { "on" } else { "off" }.to_string())
                        .font(rune::tok::TextStyle::new(9.0, 600.0).mono())
                        .color(ink("#71717a")),
                ),
        );
        let ready = if chat_selected {
            !s.workspace_id.trim().is_empty()
        } else {
            !s.group_id.trim().is_empty()
        };
        send = send.child(
            row()
                .key("cloud-sendrow")
                .w_full()
                .items_center()
                .justify_center()
                .py(8.0)
                .radius(8.0)
                .fill(ink(if ready && !s.sending {
                    "#f4f4f5"
                } else {
                    "#ffffff0d"
                }))
                .role("button")
                .focusable(true)
                .label("Send to cloud")
                .hover(ink(if ready && !s.sending {
                    "#ffffff"
                } else {
                    "#ffffff0d"
                }))
                .on_press_enter(move |s: &mut S| {
                    send_cloud(s.cloud_mut());
                })
                .child(
                    text(
                        if s.sending {
                            "Sending…"
                        } else {
                            "Send to Cloud"
                        }
                        .to_string(),
                    )
                    .key("cloud-send-button")
                    .font(rune::tok::TextStyle::new(11.0, 600.0))
                    .color(ink(if ready && !s.sending {
                        "#09090b"
                    } else {
                        "#52525b"
                    })),
                ),
        );
        if let Some(notice) = &s.notice {
            send = send.child(
                text(notice.clone())
                    .key("cloud-notice")
                    .font(rune::tok::TextStyle::new(10.0, 400.0))
                    .wrap()
                    .color(ink("#a1a1aa")),
            );
        }
        body = body.child(send);
    }

    // Handoffs.
    {
        let mut section = col()
            .key("cloud-handoffs")
            .w_full()
            .gap(7.0)
            .radius(12.0)
            .fill(ink("#ffffff05"))
            .border(1.0, ink("#ffffff10"))
            .px(12.0)
            .py(11.0)
            .child(
                row()
                    .w_full()
                    .items_center()
                    .gap(6.0)
                    .child(
                        text("Handoffs".to_string())
                            .key("cloud-handoffs-title")
                            .grow(1.0)
                            .font(rune::tok::TextStyle::new(11.5, 600.0))
                            .color(ink("#e4e4e7")),
                    )
                    .child(
                        text(s.handoffs.len().to_string())
                            .key("cloud-handoffs-count")
                            .font(rune::tok::TextStyle::new(9.0, 650.0))
                            .px(5.0)
                            .py(1.0)
                            .radius(5.0)
                            .fill(ink("#ffffff0d"))
                            .color(ink("#a1a1aa")),
                    ),
            );
        if s.handoffs.is_empty() {
            section = section.child(
                text("Nothing sent yet. A handoff appears here with its branch.".to_string())
                    .key("cloud-handoffs-empty")
                    .font(rune::tok::TextStyle::new(9.5, 400.0))
                    .wrap()
                    .color(ink("#52525b")),
            );
        }
        for h in &s.handoffs {
            let (chip_bg, chip_ink) = h.chip();
            let id = h.id.clone();
            let mut card = col()
                .key(format!("cloud-handoff-{id}"))
                .w_full()
                .gap(4.0)
                .radius(9.0)
                .fill(ink("#0c0c0c"))
                .border(1.0, ink("#ffffff0d"))
                .px(10.0)
                .py(8.0)
                .child(
                    row()
                        .key(format!("cloud-handoff-{id}-head"))
                        .w_full()
                        .items_center()
                        .gap(6.0)
                        .child(
                            text(h.status.clone())
                                .key(format!("cloud-handoff-{id}-status"))
                                .font(rune::tok::TextStyle::new(9.0, 600.0))
                                .px(5.0)
                                .py(1.0)
                                .radius(4.0)
                                .fill(ink(chip_bg))
                                .color(ink(chip_ink)),
                        )
                        .child(
                            text(
                                match h.kind.as_str() {
                                    "group" => "group",
                                    "workspace" => "workspace",
                                    _ => "chat",
                                }
                                .to_string(),
                            )
                            .font(rune::tok::TextStyle::new(8.5, 550.0))
                            .px(5.0)
                            .py(1.0)
                            .radius(4.0)
                            .fill(ink("#ffffff0d"))
                            .color(ink("#a1a1aa")),
                        )
                        .child(
                            text(h.label())
                                .key(format!("cloud-handoff-{id}-title"))
                                .grow(1.0)
                                .min_w(0.0)
                                .truncate()
                                .font(rune::tok::TextStyle::new(10.5, 500.0))
                                .color(ink("#e4e4e7")),
                        )
                        .child(
                            text(format_time(&h.updated))
                                .key(format!("cloud-handoff-{id}-time"))
                                .font(rune::tok::TextStyle::new(9.0, 400.0))
                                .color(ink("#52525b")),
                        ),
                )
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .gap(6.0)
                        .child(
                            text(h.branch.clone())
                                .key(format!("cloud-handoff-{id}-branch"))
                                .grow(1.0)
                                .min_w(0.0)
                                .truncate()
                                .font(rune::tok::TextStyle::new(9.5, 400.0).mono())
                                .color(ink("#a1a1aa")),
                        )
                        .child(
                            text(match h.kind.as_str() {
                                "workspace" => format!("{} chats", h.chats),
                                "group" => "board".to_string(),
                                _ => h.chat_id.chars().take(10).collect::<String>(),
                            })
                            .font(rune::tok::TextStyle::new(9.0, 400.0).mono())
                            .color(ink("#52525b")),
                        ),
                );
            if !h.task.is_empty() {
                card = card.child(
                    text(h.task.clone())
                        .key(format!("cloud-handoff-{id}-task"))
                        .font(rune::tok::TextStyle::new(10.0, 400.0))
                        .wrap()
                        .color(ink("#a1a1aa")),
                );
            }
            let mut meta = format!("{} · {}", h.workspace_id, h.origin);
            if !h.workspace_mode.is_empty() {
                meta.push_str(&format!(" · {}", h.workspace_mode));
            }
            if !h.remote_status.is_empty() {
                meta.push_str(&format!(" · remote {}", h.remote_status));
            }
            card = card.child(
                text(meta)
                    .key(format!("cloud-handoff-{id}-meta"))
                    .font(rune::tok::TextStyle::new(9.0, 400.0).mono())
                    .color(ink("#52525b")),
            );
            if !h.note.is_empty() {
                card = card.child(
                    text(h.note.clone())
                        .key(format!("cloud-handoff-{id}-note"))
                        .wrap()
                        .font(rune::tok::TextStyle::new(9.5, 400.0))
                        .color(ink("#71717a")),
                );
            }
            if !h.run_error.is_empty() {
                card = card.child(
                    text(h.run_error.clone())
                        .key(format!("cloud-handoff-{id}-run-error"))
                        .role("alert")
                        .wrap()
                        .font(rune::tok::TextStyle::new(9.5, 400.0))
                        .color(ink("#fca5a5")),
                );
            }
            if !h.error.is_empty() {
                card = card.child(
                    text(h.error.clone())
                        .key(format!("cloud-handoff-{id}-error"))
                        .role("alert")
                        .live_region(rune::LiveRegion::Assertive)
                        .font(rune::tok::TextStyle::new(10.0, 400.0))
                        .wrap()
                        .color(ink("#f87171")),
                );
            }
            let mut actions = row().w_full().items_center().gap(6.0);
            if h.status == "sent" {
                let handoff = h.clone();
                actions = actions.child(
                    text("Open on cloud".to_string())
                        .key(format!("cloud-open-{id}"))
                        .role("button")
                        .focusable(true)
                        .label("Open this handoff on the cloud backend")
                        .h(26.0)
                        .px(9.0)
                        .radius(6.0)
                        .center()
                        .fill(ink("#7dd3fc1f"))
                        .on_press_enter(move |s: &mut S| {
                            open_on_cloud(s.cloud_mut(), &handoff);
                        })
                        .font(rune::tok::TextStyle::new(9.5, 600.0))
                        .color(ink("#bae6fd")),
                );
            }
            if h.status == "received" {
                let open = CloudOpen::for_handoff(h);
                actions = actions.child(
                    text("Open here".to_string())
                        .key(format!("cloud-open-here-{id}"))
                        .role("button")
                        .focusable(true)
                        .label("Open the imported chat or project")
                        .h(26.0)
                        .px(9.0)
                        .radius(6.0)
                        .center()
                        .fill(ink("#ffffff0d"))
                        .on_press_enter(move |s: &mut S| {
                            s.cloud_mut().requested_open = Some(open.clone());
                        })
                        .font(rune::tok::TextStyle::new(9.5, 600.0))
                        .color(ink("#e4e4e7")),
                );
            }
            let configured = s.status.as_ref().is_some_and(|status| status.configured);
            if matches!(h.status.as_str(), "staged" | "failed") && configured {
                let retry_id = id.clone();
                actions = actions.child(
                    text(
                        if s.retrying.as_deref() == Some(&id) {
                            "Retrying…"
                        } else {
                            "Retry"
                        }
                        .to_string(),
                    )
                    .key(format!("cloud-retry-{id}"))
                    .role("button")
                    .focusable(true)
                    .label("Retry this handoff")
                    .h(26.0)
                    .px(9.0)
                    .radius(6.0)
                    .center()
                    .border(1.0, ink("#ffffff14"))
                    .fill(ink("#ffffff08"))
                    .on_press_enter(move |s: &mut S| {
                        retry_handoff(s.cloud_mut(), &retry_id);
                    })
                    .font(rune::tok::TextStyle::new(9.5, 550.0))
                    .color(ink("#d4d4d8")),
                );
            }
            if matches!(h.status.as_str(), "queued" | "packaging" | "sending") {
                actions = actions.child(
                    text("Preparing package…".to_string())
                        .font(rune::tok::TextStyle::new(9.0, 400.0))
                        .color(ink("#fcd34d")),
                );
            }
            card = card.child(actions);
            section = section.child(card);
        }
        body = body.child(section);
    }
    if let Some(err) = &s.error {
        body = body.child(
            text(err.clone())
                .key("cloud-error")
                .role("alert")
                .live_region(rune::LiveRegion::Assertive)
                .font(rune::tok::TextStyle::new(10.0, 400.0))
                .color(ink("#f87171")),
        );
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_card_mounts() {
        struct T {
            cloud: CloudState,
        }
        impl CloudHost for T {
            fn cloud_mut(&mut self) -> &mut CloudState {
                &mut self.cloud
            }
        }
        let env = rune::Env::new(true, 1.0);
        let cloud = CloudState {
            handoffs: vec![CloudHandoff {
                id: "h1".to_string(),
                kind: "chat".to_string(),
                title: "Ship it".to_string(),
                chat_id: "chat-1".to_string(),
                workspace_id: "ws-1".to_string(),
                status: "sent".to_string(),
                branch: "cloud/x".to_string(),
                ..CloudHandoff::default()
            }],
            ..CloudState::default()
        };
        let mut rt = rune::Runtime::new(
            T { cloud },
            |s: &T, _: &mut rune::Cx<T>| cloud_view::<T>(&s.cloud),
            (1280.0, 900.0),
            env,
        );
        rt.frame(0.0);
        for key in [
            "cloud-handoffs",
            "cloud-handoff-h1",
            "cloud-handoff-h1-status",
            "cloud-open-h1",
        ] {
            assert!(rt.find(key).is_some(), "{key} mounted");
        }
    }

    #[test]
    fn status_parses_with_defaults() {
        let v = serde_json::json!({
            "origin": "desk", "cap": 4, "configured": true, "cloud_host": "vps",
            "runs": [{"running": true, "chat_id": "c1"}],
        });
        let s = CloudStatus::from_json(&v);
        assert_eq!(s.origin, "desk");
        assert_eq!(s.runs.len(), 1);
        let empty = CloudStatus::from_json(&serde_json::json!({}));
        assert_eq!(empty.origin, "local");
        assert_eq!(empty.cap, 10);
        assert!(!empty.configured);
    }

    #[test]
    fn handoff_chip_colors_match_status_color() {
        let sent = CloudHandoff {
            status: "sent".to_string(),
            ..CloudHandoff::default()
        };
        assert_eq!(sent.chip().1, "#6ee7b7");
        let staged = CloudHandoff {
            status: "staged".to_string(),
            ..CloudHandoff::default()
        };
        assert_eq!(staged.chip().1, "#7dd3fc");
        let failed = CloudHandoff {
            status: "failed".to_string(),
            ..CloudHandoff::default()
        };
        assert_eq!(failed.chip().1, "#fca5a5");
        let other = CloudHandoff {
            status: "weird".to_string(),
            ..CloudHandoff::default()
        };
        assert_eq!(other.chip().1, "#d4d4d8");
    }

    #[test]
    fn group_and_connect_payloads_parse() {
        let group = GroupEntry::from_json(&serde_json::json!({
            "id": "polish-1",
            "title": "Polish",
            "status": "running",
            "workspace_path": "D:/work",
            "active_item": {"title": "Fix tests"}
        }));
        assert_eq!(group.id, "polish-1");
        assert_eq!(group.active_item, "Fix tests");
        let target = CloudConnect::from_json(&serde_json::json!({
            "target": {"url":"http://100.1.2.3:8123","host":"100.1.2.3","port":8123,"token":"abc"}
        }));
        assert_eq!(target.host, "100.1.2.3");
        assert_eq!(target.port, 8123);
        assert_eq!(target.token, "abc");
    }

    #[test]
    fn send_body_switches_between_chat_and_group() {
        let chat = cloud_send_body("_general", "chat-1", "", "task", true, false);
        assert_eq!(chat["chat_id"], "chat-1");
        assert_eq!(chat["start"], true);
        assert!(chat.get("group_id").is_none());
        let group = cloud_send_body("_general", "", "group-1", "", false, true);
        assert_eq!(group["group_id"], "group-1");
        assert_eq!(group["start"], false);
        assert!(group.get("chat_id").is_none());
    }

    #[test]
    fn settings_and_group_send_form_mount() {
        struct T {
            cloud: CloudState,
        }
        impl CloudHost for T {
            fn cloud_mut(&mut self) -> &mut CloudState {
                &mut self.cloud
            }
        }
        let env = rune::Env::new(true, 1.0);
        let cloud = CloudState {
            settings_open: true,
            kind: CloudKind::Group,
            groups: vec![GroupEntry {
                id: "g1".to_string(),
                title: "Polish".to_string(),
                status: "paused".to_string(),
                ..GroupEntry::default()
            }],
            group_id: "g1".to_string(),
            ..CloudState::default()
        };
        let mut rt = rune::Runtime::new(
            T { cloud },
            |s: &T, _: &mut rune::Cx<T>| cloud_view::<T>(&s.cloud),
            (1280.0, 900.0),
            env,
        );
        rt.frame(0.0);
        for key in [
            "cloud-settings",
            "cloud-url",
            "cloud-token",
            "cloud-kind-group",
            "cloud-group-g1",
            "cloud-start-toggle",
        ] {
            assert!(rt.find(key).is_some(), "{key} mounted");
        }
    }

    #[test]
    fn cloud_config_save_and_group_send_hit_the_backend() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured = bodies.clone();
        std::thread::spawn(move || {
            for _ in 0..10 {
                let (mut sock, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                let mut buf = [0u8; 8192];
                let mut raw = Vec::new();
                while let Ok(n) = sock.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&raw).to_string();
                let content_length = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                let header_end = raw
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .map(|index| index + 4)
                    .unwrap_or(raw.len());
                let mut body = raw[header_end..].to_vec();
                while body.len() < content_length {
                    let mut more = vec![0u8; content_length - body.len()];
                    match sock.read(&mut more) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => body.extend_from_slice(&more[..n]),
                    }
                }
                if head.starts_with("POST /api/cloud/send") {
                    captured
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&body).to_string());
                }
                let body = if head.contains("/api/cloud/status") {
                    r#"{"origin":"desk","cap":10,"configured":true,"cloud_host":"vps","has_token":true,"source":"config","url":"http://vps:8123","runs":[]}"#.to_string()
                } else if head.contains("/api/cloud/config") {
                    r#"{"config":{"configured":true,"has_token":true}}"#.to_string()
                } else if head.contains("/api/cloud/send") {
                    r#"{"handoff":{"id":"h1","kind":"group","title":"Polish","group_id":"g1","workspace_id":"ws1","branch":"cloud/x","status":"queued","origin":"desk","chats":0,"start":true,"created_at":"2026-12-01T00:00:00Z","updated_at":"2026-12-01T00:00:00Z"}}"#.to_string()
                } else {
                    "{}".to_string()
                };
                let _ = sock.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        let mut s = CloudState {
            host: "127.0.0.1".to_string(),
            port,
            auto: false,
            url_edit: TextEdit::new(format!("http://127.0.0.1:{port}")),
            token_edit: TextEdit::new("token"),
            kind: CloudKind::Group,
            group_id: "g1".to_string(),
            start_after: true,
            ..CloudState::default()
        };
        save_cloud_config(&mut s);
        let mut waited = 0;
        while s.testing && waited < 300 {
            poll_cloud_state(&mut s, 0.0);
            std::thread::sleep(std::time::Duration::from_millis(10));
            waited += 1;
        }
        assert!(s.config_note.as_deref().unwrap_or("").contains("saved"));
        assert_eq!(
            s.status.as_ref().map(|status| status.origin.as_str()),
            Some("desk")
        );
        send_cloud(&mut s);
        waited = 0;
        while s.sending && waited < 300 {
            poll_cloud_state(&mut s, 0.0);
            std::thread::sleep(std::time::Duration::from_millis(10));
            waited += 1;
        }
        assert!(!s.sending);
        let sent = bodies.lock().unwrap().join("\n");
        assert!(sent.contains("\"group_id\":\"g1\""), "body: {sent}");
        assert!(sent.contains("\"start\":true"), "body: {sent}");
        assert!(sent.contains("\"workspace_id\":\"\""), "body: {sent}");
    }

    #[test]
    fn format_time_shapes() {
        assert_eq!(format_time("2026-11-09T14:30:00Z"), "Nov 9, 14:30");
        assert_eq!(format_time(""), "—");
        assert_eq!(format_time("garbage"), "garbage");
    }
}
