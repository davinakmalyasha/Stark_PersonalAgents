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
    pub build: String,
    pub app_version: String,
    pub runs: Vec<CloudRun>,
    pub remote_ok: bool,
    pub remote_origin: String,
    pub remote_cap: i64,
    pub remote_build: String,
    pub remote_app_version: String,
    pub remote_latency_ms: u64,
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
            build: v
                .get("build")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            app_version: v
                .get("app_version")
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
            remote_build: v
                .get("remote")
                .and_then(|remote| remote.get("build"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            remote_app_version: v
                .get("remote")
                .and_then(|remote| remote.get("app_version"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            remote_latency_ms: v
                .get("remote")
                .and_then(|remote| remote.get("latency_ms"))
                .and_then(|x| x.as_u64())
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
    pub remote_state: String,
    pub remote_run: bool,
    pub remote_checked_at: String,
    pub pulled_at: String,
    pub return_branch: String,
    pub return_path: String,
    pub return_note: String,
    pub return_stat: String,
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
            remote_state: str_of("remote_state"),
            remote_run: v
                .get("remote_run")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            remote_checked_at: str_of("remote_checked_at"),
            pulled_at: str_of("pulled_at"),
            return_branch: str_of("return_branch"),
            return_path: str_of("return_path"),
            return_note: str_of("return_note"),
            return_stat: str_of("return_stat"),
            updated: str_of("updated_at"),
        }
    }

    /// Chip colors (`statusColor`): sent/received emerald, staged sky,
    /// failed red, everything else zinc.
    pub fn chip(&self) -> (&'static str, &'static str) {
        match self.state().as_str() {
            "returned" => ("#064e3b55", "#6ee7b7"),
            "failed" => ("#7f1d1d55", "#fca5a5"),
            "running" => ("#0c4a6e55", "#7dd3fc"),
            "preparing" | "uploading" | "queued" => ("#78350f55", "#fcd34d"),
            "staged" => ("#0c4a6e55", "#7dd3fc"),
            "paused" | "stopped" => ("#713f1255", "#fcd34d"),
            "done" | "imported" => ("#064e3b55", "#6ee7b7"),
            _ => ("#27272a", "#d4d4d8"),
        }
    }

    /// User-facing lifecycle state. The backend keeps transport statuses
    /// (`sent`, `received`, `staged`); the UI folds them into the one model the
    /// panel and activity sheet use everywhere.
    pub fn state(&self) -> String {
        if !self.pulled_at.trim().is_empty() {
            return "returned".to_string();
        }
        match self.status.as_str() {
            "queued" => "queued".to_string(),
            "packaging" => "preparing".to_string(),
            "sending" => "uploading".to_string(),
            "staged" => "staged".to_string(),
            "failed" => "failed".to_string(),
            _ => match self.remote_state.as_str() {
                "running" => "running".to_string(),
                "paused" => "paused".to_string(),
                "stopped" => "stopped".to_string(),
                "failed" => "failed".to_string(),
                "done" | "finished" => "done".to_string(),
                "returned" => "returned".to_string(),
                _ if self.remote_run => "running".to_string(),
                _ if self.status == "sent" || self.status == "received" => "imported".to_string(),
                other if !other.is_empty() => other.to_string(),
                _ if !self.status.is_empty() => self.status.clone(),
                _ => "queued".to_string(),
            },
        }
    }

    pub fn state_label(&self) -> &'static str {
        match self.state().as_str() {
            "queued" => "Queued",
            "preparing" => "Preparing",
            "uploading" => "Uploading",
            "staged" => "Package ready",
            "failed" => "Needs attention",
            "running" => "Running",
            "paused" => "Paused",
            "stopped" => "Stopped",
            "done" => "Done",
            "returned" => "Returned",
            "imported" => "Imported",
            _ => "Sent",
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.state().as_str(),
            "queued" | "preparing" | "uploading" | "running"
        )
    }

    pub fn needs_attention(&self) -> bool {
        matches!(
            self.state().as_str(),
            "failed" | "paused" | "staged" | "stopped"
        )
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
    Workspace,
    Group,
}

/// Filter chips in the Cloud activity sheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CloudActivityFilter {
    #[default]
    All,
    Active,
    Attention,
    Returned,
}

impl CloudActivityFilter {
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Active => "Active",
            Self::Attention => "Needs attention",
            Self::Returned => "Returned",
        }
    }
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
    pub handoffs_error: String,
    pub workspaces_error: String,
    pub chats_error: String,
    pub groups_error: String,
    pub sync_error: String,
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
    Pulled(Result<serde_json::Value, String>, String),
    Applied(Result<serde_json::Value, String>, String),
    Stopped(Result<CloudHandoff, String>, String),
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
    pub loading_since: f64,
    pub board_loading: bool,
    pub board_loading_since: f64,
    pub sending: bool,
    pub error: Option<String>,
    pub handoffs_error: Option<String>,
    pub workspaces_error: Option<String>,
    pub chats_error: Option<String>,
    pub groups_error: Option<String>,
    pub sync_error: Option<String>,
    pub last_ok: f64,
    pub auto: bool,
    pub settings_open: bool,
    pub activity_open: bool,
    pub activity_filter: CloudActivityFilter,
    pub picker_open: bool,
    pub picker_search: TextEdit,
    pub selected_handoff: Option<String>,
    pub pulling: Option<String>,
    pub applying: Option<String>,
    pub stopping: Option<String>,
    pub pull_error: Option<String>,
    pub pull_notice: Option<String>,
    pub pending_replace: Option<String>,
    pub pending_pull: Option<String>,
    pub pending_merge: Option<String>,
    pub back_to_local: bool,
    pub url_edit: TextEdit,
    pub token_edit: TextEdit,
    pub testing: bool,
    pub config_note: Option<String>,
    pub config_error: Option<String>,
    pub retrying: Option<String>,
    pub pending_connect: Option<(CloudConnect, CloudOpen)>,
    pub requested_open: Option<CloudOpen>,
    /// A chat action asked to send before the cloud board finished loading.
    pub pending_send: Option<(String, String)>,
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
            .field("activity", &self.activity_open)
            .field("picker", &self.picker_open)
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
            loading_since: self.loading_since,
            board_loading: self.board_loading,
            board_loading_since: self.board_loading_since,
            sending: self.sending,
            error: self.error.clone(),
            handoffs_error: self.handoffs_error.clone(),
            workspaces_error: self.workspaces_error.clone(),
            chats_error: self.chats_error.clone(),
            groups_error: self.groups_error.clone(),
            sync_error: self.sync_error.clone(),
            last_ok: self.last_ok,
            auto: self.auto,
            settings_open: self.settings_open,
            activity_open: self.activity_open,
            activity_filter: self.activity_filter,
            picker_open: self.picker_open,
            picker_search: self.picker_search.clone(),
            selected_handoff: self.selected_handoff.clone(),
            pulling: self.pulling.clone(),
            applying: self.applying.clone(),
            stopping: self.stopping.clone(),
            pull_error: self.pull_error.clone(),
            pull_notice: self.pull_notice.clone(),
            pending_replace: self.pending_replace.clone(),
            pending_pull: self.pending_pull.clone(),
            pending_merge: self.pending_merge.clone(),
            back_to_local: self.back_to_local,
            url_edit: self.url_edit.clone(),
            token_edit: self.token_edit.clone(),
            testing: self.testing,
            config_note: self.config_note.clone(),
            config_error: self.config_error.clone(),
            retrying: self.retrying.clone(),
            pending_connect: self.pending_connect.clone(),
            requested_open: self.requested_open.clone(),
            pending_send: self.pending_send.clone(),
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
            loading_since: 0.0,
            board_loading: false,
            board_loading_since: 0.0,
            sending: false,
            error: None,
            handoffs_error: None,
            workspaces_error: None,
            chats_error: None,
            groups_error: None,
            sync_error: None,
            last_ok: 0.0,
            auto: true,
            settings_open: false,
            activity_open: false,
            activity_filter: CloudActivityFilter::All,
            picker_open: false,
            picker_search: TextEdit::new(""),
            selected_handoff: None,
            pulling: None,
            applying: None,
            stopping: None,
            pull_error: None,
            pull_notice: None,
            pending_replace: None,
            pending_pull: None,
            pending_merge: None,
            back_to_local: false,
            url_edit: TextEdit::new(""),
            token_edit: TextEdit::new("").secure(),
            testing: false,
            config_note: None,
            config_error: None,
            retrying: None,
            pending_connect: None,
            requested_open: None,
            pending_send: None,
            inbox: None,
            agent_tx: None,
        }
    }
}

/// Host access for the board.
pub trait CloudHost {
    fn cloud_mut(&mut self) -> &mut CloudState;
}

type CloudAction<S> = Box<dyn Fn(&mut S) + 'static>;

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
    s.loading_since = 0.0;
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
    s.board_loading_since = 0.0;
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
    // Handoffs + pickers are best-effort, but their failures are carried into
    // the board so the panel can show a retry instead of an empty list.
    let mut handoffs_error = String::new();
    let mut sync_error = String::new();
    let handoffs = match crate::transport::get_json(host, port, "/api/cloud/handoffs?sync=1") {
        Ok(value) => {
            sync_error = value
                .get("sync_error")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            value
                .get("handoffs")
                .and_then(|x| x.as_array())
                .map(|a| a.iter().map(CloudHandoff::from_json).collect())
                .unwrap_or_default()
        }
        Err(error) => {
            handoffs_error = error;
            Vec::new()
        }
    };
    let mut workspaces_error = String::new();
    let workspaces: Vec<WorkspaceEntry> =
        match crate::transport::get_json(host, port, "/api/workspaces") {
            Ok(value) => value
                .get("workspaces")
                .and_then(|x| x.as_array())
                .map(|a| {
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
                .unwrap_or_default(),
            Err(error) => {
                workspaces_error = error;
                Vec::new()
            }
        };
    let pick = if workspace_id.trim().is_empty() {
        workspaces.first().map(|w| w.id.clone()).unwrap_or_default()
    } else {
        workspace_id.to_string()
    };
    let mut chats_error = String::new();
    let chats: Vec<ChatEntry> = if pick.is_empty() {
        Vec::new()
    } else {
        match crate::transport::get_json(host, port, &format!("/api/workspaces/{pick}/chats")) {
            Ok(value) => value
                .get("chats")
                .and_then(|x| x.as_array())
                .map(|a| {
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
                .unwrap_or_default(),
            Err(error) => {
                chats_error = error;
                Vec::new()
            }
        }
    };
    let mut groups_error = String::new();
    let groups = match crate::transport::get_json(host, port, "/api/groups") {
        Ok(value) => value
            .get("projects")
            .and_then(|x| x.as_array())
            .map(|a| a.iter().map(GroupEntry::from_json).collect::<Vec<_>>())
            .unwrap_or_default(),
        Err(error) => {
            groups_error = error;
            Vec::new()
        }
    };
    Ok(CloudBoard {
        status,
        handoffs,
        workspaces,
        chats,
        chats_for: pick,
        groups,
        handoffs_error,
        workspaces_error,
        chats_error,
        groups_error,
        sync_error,
    })
}

#[cfg(target_arch = "wasm32")]
async fn fetch_board_wasm(workspace_id: &str) -> Result<CloudBoard, String> {
    let status = match crate::transport::fetch_json("/api/cloud/status").await {
        Ok(v) => Some(CloudStatus::from_json(&v)),
        Err(e) => return Err(e),
    };
    let mut handoffs_error = String::new();
    let mut sync_error = String::new();
    let handoffs = match crate::transport::fetch_json("/api/cloud/handoffs?sync=1").await {
        Ok(value) => {
            sync_error = value
                .get("sync_error")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            value
                .get("handoffs")
                .and_then(|x| x.as_array())
                .map(|a| a.iter().map(CloudHandoff::from_json).collect())
                .unwrap_or_default()
        }
        Err(error) => {
            handoffs_error = error;
            Vec::new()
        }
    };
    let mut workspaces_error = String::new();
    let workspaces: Vec<WorkspaceEntry> =
        match crate::transport::fetch_json("/api/workspaces").await {
            Ok(value) => value
                .get("workspaces")
                .and_then(|x| x.as_array())
                .map(|a| {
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
                .unwrap_or_default(),
            Err(error) => {
                workspaces_error = error;
                Vec::new()
            }
        };
    let pick = if workspace_id.trim().is_empty() {
        workspaces.first().map(|w| w.id.clone()).unwrap_or_default()
    } else {
        workspace_id.to_string()
    };
    let mut chats_error = String::new();
    let chats: Vec<ChatEntry> = if pick.is_empty() {
        Vec::new()
    } else {
        match crate::transport::fetch_json(&format!("/api/workspaces/{pick}/chats")).await {
            Ok(value) => value
                .get("chats")
                .and_then(|x| x.as_array())
                .map(|a| {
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
                .unwrap_or_default(),
            Err(error) => {
                chats_error = error;
                Vec::new()
            }
        }
    };
    let mut groups_error = String::new();
    let groups = match crate::transport::fetch_json("/api/groups").await {
        Ok(value) => value
            .get("projects")
            .and_then(|x| x.as_array())
            .map(|a| a.iter().map(GroupEntry::from_json).collect::<Vec<_>>())
            .unwrap_or_default(),
        Err(error) => {
            groups_error = error;
            Vec::new()
        }
    };
    Ok(CloudBoard {
        status,
        handoffs,
        workspaces,
        chats,
        chats_for: pick,
        groups,
        handoffs_error,
        workspaces_error,
        chats_error,
        groups_error,
        sync_error,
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
    let task = s.task_edit.text.trim().to_string();
    let (ws, chat, group_id, start) = (
        s.workspace_id.clone(),
        if s.kind == CloudKind::Chat {
            s.chat_id.clone()
        } else {
            String::new()
        },
        s.group_id.clone(),
        s.start_after && (group || !task.is_empty()),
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

/// Bring a cloud handoff back. `replace` only applies to chat histories; a
/// workspace always lands on a fresh review branch/worktree.
pub fn pull_handoff(s: &mut CloudState, id: &str, replace: bool) {
    if s.pulling.is_some() {
        return;
    }
    if !s.status.as_ref().is_some_and(|status| status.configured) {
        s.pull_error = Some("Cloud is not configured. Add a target first.".to_string());
        return;
    }
    s.pulling = Some(id.to_string());
    s.pull_error = None;
    s.pull_notice = None;
    let tx = sender(s);
    let (host, port, id) = (s.host.clone(), s.port, id.to_string());
    let body = serde_json::json!({ "replace": replace });
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let path = format!("/api/cloud/handoffs/{id}/pull");
        let result = crate::transport::fetch_send("POST", &path, Some(&body))
            .await
            .and_then(|value| {
                if value.get("handoff").is_some() {
                    Ok(value)
                } else {
                    Err("Cloud return returned no handoff.".to_string())
                }
            });
        let _ = tx.send(CloudMsg::Pulled(result, id));
        let _ = (host, port);
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let path = format!("/api/cloud/handoffs/{id}/pull");
        let result =
            crate::transport::send_json(&host, port, "POST", &path, &body).and_then(|value| {
                if value.get("handoff").is_some() {
                    Ok(value)
                } else {
                    Err("Cloud return returned no handoff.".to_string())
                }
            });
        let _ = tx.send(CloudMsg::Pulled(result, id));
    });
}

/// Switch this desktop to the configured cloud backend without opening a
/// specific handoff.
pub fn open_cloud_backend(s: &mut CloudState) {
    if !s.status.as_ref().is_some_and(|status| status.configured) {
        s.settings_open = true;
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
        let _ = tx.send(CloudMsg::Connected(result, CloudOpen::default()));
        let _ = (host, port);
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let result = crate::transport::get_json(&host, port, "/api/cloud/connect")
            .map(|value| CloudConnect::from_json(&value));
        let _ = tx.send(CloudMsg::Connected(result, CloudOpen::default()));
    });
}

/// Stop the active cloud run or board for a handoff.
pub fn stop_handoff(s: &mut CloudState, id: &str) {
    if s.stopping.is_some() {
        return;
    }
    s.stopping = Some(id.to_string());
    s.pull_error = None;
    s.pull_notice = None;
    let tx = sender(s);
    let (host, port, id) = (s.host.clone(), s.port, id.to_string());
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let path = format!("/api/cloud/handoffs/{id}/stop");
        let result = crate::transport::fetch_send("POST", &path, Some(&serde_json::json!({})))
            .await
            .and_then(|value| {
                value
                    .get("handoff")
                    .map(CloudHandoff::from_json)
                    .ok_or_else(|| "Cloud stop returned no handoff.".to_string())
            });
        let _ = tx.send(CloudMsg::Stopped(result, id));
        let _ = (host, port);
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let path = format!("/api/cloud/handoffs/{id}/stop");
        let result =
            crate::transport::send_json(&host, port, "POST", &path, &serde_json::json!({}))
                .and_then(|value| {
                    value
                        .get("handoff")
                        .map(CloudHandoff::from_json)
                        .ok_or_else(|| "Cloud stop returned no handoff.".to_string())
                });
        let _ = tx.send(CloudMsg::Stopped(result, id));
    });
}

/// Merge a returned workspace branch into the live checkout. This is an
/// explicit, second action after `pull_handoff`; the live tree is untouched
/// until the user asks for it.
pub fn apply_return(s: &mut CloudState, id: &str) {
    if s.applying.is_some() {
        return;
    }
    s.applying = Some(id.to_string());
    s.pull_error = None;
    s.pull_notice = None;
    let tx = sender(s);
    let (host, port, id) = (s.host.clone(), s.port, id.to_string());
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let path = format!("/api/cloud/handoffs/{id}/apply");
        let result =
            crate::transport::fetch_send("POST", &path, Some(&serde_json::json!({}))).await;
        let _ = tx.send(CloudMsg::Applied(result, id));
        let _ = (host, port);
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let path = format!("/api/cloud/handoffs/{id}/apply");
        let result =
            crate::transport::send_json(&host, port, "POST", &path, &serde_json::json!({}));
        let _ = tx.send(CloudMsg::Applied(result, id));
    });
}

/// Ask the shell to switch back to the saved local profile.
pub fn request_back_to_local(s: &mut CloudState) {
    s.back_to_local = true;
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

fn send_queue() -> &'static std::sync::Mutex<Option<(String, String)>> {
    static QUEUE: std::sync::OnceLock<std::sync::Mutex<Option<(String, String)>>> =
        std::sync::OnceLock::new();
    QUEUE.get_or_init(|| std::sync::Mutex::new(None))
}

/// One-click handoff requested from a chat card or the command palette.
pub fn request_cloud_send(workspace_id: &str, chat_id: &str) {
    *send_queue()
        .lock()
        .unwrap_or_else(|error| error.into_inner()) =
        Some((workspace_id.to_string(), chat_id.to_string()));
}

pub fn take_cloud_send() -> Option<(String, String)> {
    send_queue()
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
    let body = serde_json::json!({
        "url": s.url_edit.text.trim(),
        "token": s.token_edit.text.trim(),
    });
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let result =
            match crate::transport::fetch_send("POST", "/api/cloud/config", Some(&body)).await {
                Ok(_) => {
                    crate::transport::fetch_send(
                        "POST",
                        "/api/cloud/test",
                        Some(&serde_json::json!({})),
                    )
                    .await
                }
                Err(error) => Err(error),
            };
        let _ = tx.send(CloudMsg::Tested(result));
        let _ = (host, port);
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let result = crate::transport::send_json(&host, port, "POST", "/api/cloud/config", &body)
            .and_then(|_| {
                crate::transport::send_json(
                    &host,
                    port,
                    "POST",
                    "/api/cloud/test",
                    &serde_json::json!({}),
                )
            });
        let _ = tx.send(CloudMsg::Tested(result));
    });
}

/// Drain the inbox; auto-refresh both feeds at most every 10s (2s while a
/// handoff is in flight). A watchdog clears a worker that never answered so
/// the panel can retry instead of sitting on a permanent spinner.
pub fn poll_cloud_state(s: &mut CloudState, clock: f64) -> bool {
    let mut changed = false;
    while let Some(msg) = s.inbox.as_ref().and_then(|rx| rx.try_recv().ok()) {
        match msg {
            CloudMsg::Active(Ok(active)) => {
                s.active = Some(active);
                s.error = None;
                s.loading = false;
                s.loading_since = 0.0;
                changed = true;
            }
            CloudMsg::Active(Err(message)) => {
                s.error = Some(message);
                s.loading = false;
                s.loading_since = 0.0;
                changed = true;
            }
            CloudMsg::Board(Ok(board)) => {
                s.status = board.status;
                s.handoffs = board.handoffs;
                s.workspaces = board.workspaces;
                s.groups = board.groups;
                s.handoffs_error =
                    (!board.handoffs_error.is_empty()).then_some(board.handoffs_error);
                s.workspaces_error =
                    (!board.workspaces_error.is_empty()).then_some(board.workspaces_error);
                s.chats_error = (!board.chats_error.is_empty()).then_some(board.chats_error);
                s.groups_error = (!board.groups_error.is_empty()).then_some(board.groups_error);
                s.sync_error = (!board.sync_error.is_empty()).then_some(board.sync_error);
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
                if s.url_edit.text.is_empty() {
                    if let Some(status) = &s.status {
                        if !status.url.is_empty() {
                            s.url_edit = TextEdit::new(status.url.clone());
                        }
                    }
                }
                s.error = None;
                if let Some((workspace_id, chat_id)) = s.pending_send.clone() {
                    if crate::transport::is_remote_backend() {
                        s.pending_send = None;
                        s.error =
                            Some("Return to local before sending another handoff.".to_string());
                    } else if s.status.as_ref().is_some_and(|status| status.configured) {
                        s.pending_send = None;
                        s.workspace_id = workspace_id;
                        s.chat_id = chat_id;
                        s.kind = CloudKind::Chat;
                        s.task_edit = TextEdit::new("");
                        send_cloud(s);
                    } else if s.status.is_some() {
                        s.pending_send = None;
                        s.settings_open = true;
                    }
                }
                s.board_loading = false;
                s.board_loading_since = 0.0;
                s.last_ok = clock;
                changed = true;
            }
            CloudMsg::Board(Err(message)) => {
                s.error = Some(message);
                if s.pending_send.take().is_some() {
                    s.settings_open = true;
                }
                s.board_loading = false;
                s.board_loading_since = 0.0;
                changed = true;
            }
            CloudMsg::Sent(result) => {
                s.sending = false;
                match result {
                    Ok(h) => {
                        let state = h.state();
                        s.notice = Some(if state == "imported" || state == "done" {
                            format!(
                                "Sent to cloud on {}. Open it on the cloud backend to continue.",
                                h.branch
                            )
                        } else if state == "failed" {
                            if h.error.is_empty() {
                                "Cloud send failed.".to_string()
                            } else {
                                h.error.clone()
                            }
                        } else if state == "staged" {
                            "Cloud is not connected. The package is ready to carry over."
                                .to_string()
                        } else {
                            format!(
                                "Queued as {} ({}). The package is being prepared.",
                                h.branch,
                                h.state_label().to_lowercase()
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
                        s.notice = Some(format!(
                            "Retry: {} ({})",
                            handoff.branch,
                            handoff.state_label()
                        ));
                        refresh_board(s);
                    }
                    Err(message) => s.error = Some(message),
                }
                changed = true;
            }
            CloudMsg::Pulled(result, id) => {
                s.pulling = None;
                s.pending_replace = None;
                s.pending_pull = None;
                match result {
                    Ok(value) => {
                        s.pull_error = None;
                        s.pull_notice = value
                            .get("summary")
                            .and_then(|summary| summary.as_str())
                            .map(str::to_string)
                            .or_else(|| Some("Cloud work brought back.".to_string()));
                        s.selected_handoff = Some(id);
                        s.activity_open = true;
                        refresh_board(s);
                    }
                    Err(message) => {
                        s.pull_error = Some(message);
                        s.activity_open = true;
                        s.selected_handoff = Some(id);
                    }
                }
                changed = true;
            }
            CloudMsg::Stopped(result, id) => {
                s.stopping = None;
                match result {
                    Ok(handoff) => {
                        s.pull_notice = Some(format!("Stopped {} on the cloud.", handoff.label()));
                        s.selected_handoff = Some(id);
                        refresh_board(s);
                    }
                    Err(message) => {
                        s.pull_error = Some(message);
                        s.selected_handoff = Some(id);
                    }
                }
                changed = true;
            }
            CloudMsg::Applied(result, id) => {
                s.applying = None;
                s.pending_merge = None;
                match result {
                    Ok(value) => {
                        s.pull_error = None;
                        s.pull_notice = value
                            .get("summary")
                            .and_then(|summary| summary.as_str())
                            .map(str::to_string)
                            .or_else(|| Some("Cloud branch merged.".to_string()));
                        s.selected_handoff = Some(id);
                        s.activity_open = true;
                        refresh_board(s);
                    }
                    Err(message) => {
                        s.pull_error = Some(message);
                        s.activity_open = true;
                        s.selected_handoff = Some(id);
                    }
                }
                changed = true;
            }
            CloudMsg::Config(Ok(status)) => {
                s.testing = false;
                s.status = Some(CloudStatus::from_json(&status));
                if let Some(status) = &s.status {
                    s.url_edit = TextEdit::new(status.url.clone());
                }
                s.token_edit = TextEdit::new("").secure();
                s.config_note = Some("Cloud target saved.".to_string());
                s.notice = Some("Cloud target saved.".to_string());
                s.error = None;
                s.settings_open = false;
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
                s.token_edit = TextEdit::new("").secure();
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
    if s.loading {
        if s.loading_since <= 0.0 {
            s.loading_since = clock;
        } else if clock - s.loading_since > 15.0 {
            s.loading = false;
            s.loading_since = 0.0;
            s.error = Some("Cloud status timed out. Retry?".to_string());
            changed = true;
        }
    }
    if s.board_loading {
        if s.board_loading_since <= 0.0 {
            s.board_loading_since = clock;
        } else if clock - s.board_loading_since > 20.0 {
            s.board_loading = false;
            s.board_loading_since = 0.0;
            s.error = Some("Cloud board timed out. Retry?".to_string());
            changed = true;
        }
    }
    let in_flight = s.handoffs.iter().any(|handoff| handoff.is_active());
    let refresh_after = if in_flight { 2.0 } else { 10.0 };
    let due = s.last_ok <= 0.0 || clock - s.last_ok > refresh_after;
    if s.auto && !s.loading && !s.board_loading && due {
        // Each refresh owns its own guard. Setting the guard here would make
        // both workers return immediately, which left the panel on
        // "connecting…" forever.
        refresh_cloud(s);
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

    /// Shell takes a request to return to the local backend.
    pub fn take_back_to_local(&mut self) -> bool {
        std::mem::take(&mut self.back_to_local)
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

fn card() -> El {
    col()
        .w_full()
        .gap(8.0)
        .radius(11.0)
        .fill(ink("#ffffff05"))
        .border(1.0, ink("#ffffff10"))
        .border_layout()
        .px(10.0)
        .py(9.0)
}

fn section_text(label: &str) -> El {
    text(label.to_uppercase())
        .font({
            let mut style = rune::tok::TextStyle::new(8.5, 650.0);
            style.tracking = 0.7;
            style
        })
        .color(ink("#71717a"))
}

fn state_color(state: &str) -> &'static str {
    match state {
        "running" | "uploading" => "#7dd3fc",
        "queued" | "preparing" | "paused" => "#fbbf24",
        "failed" => "#f87171",
        "returned" | "done" | "imported" => "#6ee7b7",
        "staged" => "#a1a1aa",
        _ => "#71717a",
    }
}

fn icon_el(size: f32, shape: rune::Shape) -> El {
    rune::el().size(size, size).inert().shape(shape)
}

fn small_button<S: CloudHost + 'static>(
    key: impl Into<String>,
    label: &str,
    primary: bool,
    on_press: impl Fn(&mut S) + 'static,
) -> El {
    let mut el = text(label.to_string())
        .key(key.into())
        .role("button")
        .focusable(true)
        .label(label.to_string())
        .h(27.0)
        .px(9.0)
        .radius(7.0)
        .center()
        .on_press_enter(on_press)
        .font(rune::tok::TextStyle::new(10.0, 550.0));
    el = if primary {
        el.fill(ink("#f4f4f5")).color(ink("#09090b"))
    } else {
        el.fill(ink("#ffffff08"))
            .border(1.0, ink("#ffffff14"))
            .border_layout()
            .hover(ink("#ffffff12"))
            .color(ink("#d4d4d8"))
    };
    el
}

fn icon_button<S: CloudHost + 'static>(
    key: &str,
    label: &str,
    shape: rune::Shape,
    on_press: impl Fn(&mut S) + 'static,
) -> El {
    rune::el()
        .key(key.to_string())
        .role("button")
        .focusable(true)
        .label(label.to_string())
        .size(22.0, 22.0)
        .radius(6.0)
        .center()
        .hover(ink("#ffffff10"))
        .on_press_enter(on_press)
        .child(icon_el(13.0, shape))
}

fn state_chip(h: &CloudHandoff) -> El {
    let (bg, fg) = h.chip();
    text(h.state_label().to_string())
        .key(format!("cloud-handoff-{}-status", h.id))
        .font(rune::tok::TextStyle::new(8.5, 650.0))
        .px(5.0)
        .py(1.0)
        .radius(4.0)
        .fill(ink(bg))
        .color(ink(fg))
}

fn connection_dot(color: &'static str, key: &str) -> El {
    rune::el()
        .key(key.to_string())
        .size(7.0, 7.0)
        .radius(3.5)
        .fill(ink(color))
}

fn connection_state(s: &CloudState) -> (&'static str, &'static str, String) {
    let backend = crate::transport::is_remote_backend();
    if backend {
        let host = s
            .status
            .as_ref()
            .map(|status| status.origin.clone())
            .filter(|origin| !origin.is_empty())
            .unwrap_or_else(|| "cloud".to_string());
        return ("#7dd3fc", "Cloud backend", host);
    }
    let Some(status) = &s.status else {
        if s.loading || s.board_loading || s.error.is_none() {
            return (
                "#fbbf24",
                "Connecting",
                "Checking the local API…".to_string(),
            );
        }
        return (
            "#f87171",
            "Unavailable",
            "The local cloud API did not answer.".to_string(),
        );
    };
    if !status.configured {
        return (
            "#71717a",
            "Not connected",
            "Add a VPS target to send work.".to_string(),
        );
    }
    if status.remote_ok {
        let host = if status.cloud_host.is_empty() {
            status.url.clone()
        } else {
            status.cloud_host.clone()
        };
        return ("#6ee7b7", "Connected", host);
    }
    let detail = if status.remote_error.is_empty() {
        "Waiting for the cloud status.".to_string()
    } else {
        status.remote_error.clone()
    };
    ("#f87171", "Unreachable", detail)
}

fn cloud_header<S: CloudHost + 'static>(s: &CloudState) -> El {
    let (dot, state, _) = connection_state(s);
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
    let backend = crate::transport::is_remote_backend();
    let mut head = row()
        .key("cloud-head")
        .w_full()
        .items_center()
        .gap(6.0)
        .child(
            text("Cloud".to_string())
                .key("cloud-title")
                .font(rune::tok::TextStyle::new(12.5, 650.0))
                .color(ink("#f4f4f5")),
        )
        .child(connection_dot(dot, "cloud-head-dot"))
        .child(
            text(state.to_string())
                .font(rune::tok::TextStyle::new(8.5, 500.0))
                .color(ink("#71717a")),
        )
        .child(rune::el().grow(1.0))
        .child(icon_button(
            "cloud-refresh",
            "Refresh cloud status",
            refresh_glyph,
            |s: &mut S| {
                let c = s.cloud_mut();
                refresh_cloud(c);
                refresh_board(c);
            },
        ));
    if !backend {
        head = head.child(icon_button(
            "cloud-settings-toggle",
            "Cloud target settings",
            settings_glyph,
            |s: &mut S| {
                let c = s.cloud_mut();
                c.settings_open = !c.settings_open;
                c.config_error = None;
                c.config_note = None;
            },
        ));
    }
    head
}

fn connection_card<S: CloudHost + 'static>(s: &CloudState) -> El {
    let Some(status) = &s.status else {
        let mut body = card().key("cloud-status");
        if s.loading || s.board_loading || s.error.is_none() {
            body = body
                .child(
                    row()
                        .items_center()
                        .gap(7.0)
                        .child(
                            rune::el()
                                .size(11.0, 11.0)
                                .inert()
                                .shape(crate::icons::loader(11.0, ink("#71717a"))),
                        )
                        .child(
                            text("Connecting to cloud…".to_string())
                                .font(rune::tok::TextStyle::new(10.5, 500.0))
                                .color(ink("#a1a1aa")),
                        ),
                )
                .child(
                    text("Checking the target and the live runs.".to_string())
                        .font(rune::tok::TextStyle::new(9.0, 400.0))
                        .color(ink("#52525b")),
                );
        } else {
            body = body
                .child(
                    text("Cloud status is unavailable.".to_string())
                        .font(rune::tok::TextStyle::new(10.5, 600.0))
                        .color(ink("#fca5a5")),
                )
                .child(
                    text(
                        s.error
                            .clone()
                            .unwrap_or_else(|| "Retry the connection.".to_string()),
                    )
                    .wrap()
                    .font(rune::tok::TextStyle::new(9.0, 400.0))
                    .color(ink("#71717a")),
                )
                .child(small_button(
                    "cloud-retry-status",
                    "Retry",
                    false,
                    |s: &mut S| {
                        let c = s.cloud_mut();
                        refresh_cloud(c);
                        refresh_board(c);
                    },
                ));
        }
        return body;
    };
    let (dot, state, detail) = connection_state(s);
    let mut body = card().key("cloud-status").gap(7.0).child(
        row()
            .w_full()
            .items_center()
            .gap(7.0)
            .child(connection_dot(dot, "cloud-dot"))
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(1.0)
                    .child(
                        text(state.to_string())
                            .key("cloud-state")
                            .font(rune::tok::TextStyle::new(11.0, 600.0))
                            .color(ink("#e4e4e7")),
                    )
                    .child(
                        text(detail.clone())
                            .key("cloud-detail")
                            .min_w(0.0)
                            .truncate()
                            .font(rune::tok::TextStyle::new(9.0, 400.0).mono())
                            .color(ink("#71717a")),
                    ),
            ),
    );
    if status.configured {
        let runs = if status.remote_ok {
            status.remote_runs.len()
        } else {
            status.runs.len()
        };
        let cap = if status.remote_ok {
            status.remote_cap
        } else {
            status.cap
        };
        let build = if status.remote_ok {
            status.remote_build.as_str()
        } else {
            status.build.as_str()
        };
        let version = if status.remote_ok {
            status.remote_app_version.as_str()
        } else {
            status.app_version.as_str()
        };
        let build = if !build.is_empty() {
            format!("build {}", build.chars().take(9).collect::<String>())
        } else if !version.is_empty() {
            format!("v{}", version.chars().take(14).collect::<String>())
        } else {
            "build unknown".to_string()
        };
        let latency = if status.remote_ok && status.remote_latency_ms > 0 {
            format!(" · {} ms", status.remote_latency_ms)
        } else {
            String::new()
        };
        body = body.child(
            text(format!("{runs} running / {cap} · {build}{latency}"))
                .key("cloud-grid")
                .w_full()
                .truncate()
                .font(rune::tok::TextStyle::new(9.0, 500.0).mono())
                .color(ink("#a1a1aa")),
        );
        if let Some(active) = &s.active {
            if active.running {
                body = body.child(
                    text(format!(
                        "Active run · {}",
                        if active.workspace_path.is_empty() {
                            active.chat_id.clone()
                        } else {
                            active.workspace_path.clone()
                        }
                    ))
                    .font(rune::tok::TextStyle::new(8.5, 400.0))
                    .truncate()
                    .color(ink("#7dd3fc")),
                );
            }
        }
        if !status.remote_ok && !status.remote_error.is_empty() {
            body = body.child(
                text(status.remote_error.clone())
                    .key("cloud-remote-error")
                    .w_full()
                    .wrap()
                    .font(rune::tok::TextStyle::new(9.0, 400.0))
                    .color(ink("#fca5a5")),
            );
        }
        let remote_backend = crate::transport::is_remote_backend();
        body = body.child(
            row()
                .w_full()
                .items_center()
                .gap(5.0)
                .child(if remote_backend {
                    small_button("cloud-back-local", "Back to local", true, |s: &mut S| {
                        request_back_to_local(s.cloud_mut());
                    })
                } else {
                    small_button("cloud-open-backend", "Open cloud", true, |s: &mut S| {
                        open_cloud_backend(s.cloud_mut());
                    })
                })
                .child(small_button(
                    "cloud-manage",
                    "Manage",
                    false,
                    |s: &mut S| {
                        s.cloud_mut().settings_open = true;
                    },
                )),
        );
    } else {
        body = body
            .child(
                text(
                    "Connect the VPS once. Handoffs and cloud runs appear here afterwards."
                        .to_string(),
                )
                .wrap()
                .font(rune::tok::TextStyle::new(9.5, 400.0))
                .color(ink("#71717a")),
            )
            .child(small_button(
                "cloud-connect",
                "Connect cloud",
                true,
                |s: &mut S| {
                    s.cloud_mut().settings_open = true;
                },
            ));
    }
    body
}

fn remote_backend_card<S: CloudHost + 'static>(s: &CloudState) -> El {
    let origin = s
        .status
        .as_ref()
        .map(|status| status.origin.clone())
        .filter(|origin| !origin.is_empty())
        .unwrap_or_else(|| "cloud".to_string());
    let runs = s
        .status
        .as_ref()
        .map(|status| status.runs.len())
        .unwrap_or(0);
    let cap = s.status.as_ref().map(|status| status.cap).unwrap_or(0);
    card()
        .key("cloud-remote-backend")
        .gap(6.0)
        .child(
            row()
                .items_center()
                .gap(6.0)
                .child(icon_el(13.0, crate::icons::cloud(13.0, ink("#7dd3fc"))))
                .child(
                    text("You are on the cloud backend".to_string())
                        .font(rune::tok::TextStyle::new(10.5, 600.0))
                        .color(ink("#bae6fd")),
                ),
        )
        .child(
            text(format!("{origin} · {runs} running / {cap}"))
                .font(rune::tok::TextStyle::new(8.5, 400.0).mono())
                .color(ink("#71717a")),
        )
        .child(
            text(
                "Sending is disabled here. Return to local to move another chat or board."
                    .to_string(),
            )
            .wrap()
            .font(rune::tok::TextStyle::new(9.0, 400.0))
            .color(ink("#71717a")),
        )
        .child(small_button(
            "cloud-back-local-card",
            "Back to local",
            true,
            |s: &mut S| request_back_to_local(s.cloud_mut()),
        ))
}

fn scope_button<S: CloudHost + 'static>(
    s: &CloudState,
    kind: CloudKind,
    key: &str,
    label: &str,
) -> El {
    let selected = s.kind == kind;
    text(label.to_string())
        .key(key.to_string())
        .grow(1.0)
        .h(26.0)
        .center()
        .radius(7.0)
        .role("button")
        .focusable(true)
        .label(format!(
            "{label}{}",
            if selected { " (selected)" } else { "" }
        ))
        .on_press_enter(move |s: &mut S| {
            let c = s.cloud_mut();
            c.kind = kind;
            if kind != CloudKind::Chat {
                c.chat_id.clear();
            }
        })
        .font(rune::tok::TextStyle::new(9.5, 550.0))
        .fill(ink(if selected { "#ffffff14" } else { "#00000000" }))
        .border(1.0, ink(if selected { "#ffffff1f" } else { "#00000000" }))
        .border_layout()
        .color(ink(if selected { "#f4f4f5" } else { "#71717a" }))
}

fn selected_workspace(s: &CloudState) -> Option<&WorkspaceEntry> {
    s.workspaces
        .iter()
        .find(|workspace| workspace.id == s.workspace_id)
}

fn selected_chat(s: &CloudState) -> Option<&ChatEntry> {
    s.chats.iter().find(|chat| chat.id == s.chat_id)
}

fn selected_group(s: &CloudState) -> Option<&GroupEntry> {
    s.groups.iter().find(|group| group.id == s.group_id)
}

fn selection_summary(s: &CloudState) -> (String, String) {
    match s.kind {
        CloudKind::Chat => {
            let workspace = selected_workspace(s)
                .map(|workspace| workspace.name.clone())
                .unwrap_or_else(|| "Choose a workspace".to_string());
            if s.chat_id.trim().is_empty() {
                (
                    "Whole workspace".to_string(),
                    format!("{workspace} · every chat"),
                )
            } else {
                let title = selected_chat(s)
                    .map(|chat| chat.title.clone())
                    .unwrap_or_else(|| "Selected chat".to_string());
                (title, workspace)
            }
        }
        CloudKind::Workspace => {
            let workspace = selected_workspace(s);
            (
                workspace
                    .map(|workspace| workspace.name.clone())
                    .unwrap_or_else(|| "Choose a workspace".to_string()),
                "Whole workspace · all chats and the work folder".to_string(),
            )
        }
        CloudKind::Group => {
            let group = selected_group(s);
            (
                group
                    .map(|group| group.title.clone())
                    .unwrap_or_else(|| "Choose a group".to_string()),
                group
                    .map(|group| format!("{} · board snapshot", group.status))
                    .unwrap_or_else(|| "No group selected".to_string()),
            )
        }
    }
}

fn picker_row<S: CloudHost + 'static>(
    s: &CloudState,
    key: String,
    title: String,
    caption: String,
    selected: bool,
    close: bool,
    pick: impl Fn(&mut CloudState) + 'static,
) -> El {
    let _ = s;
    col()
        .key(key)
        .w_full()
        .gap(1.0)
        .radius(8.0)
        .px(9.0)
        .py(6.0)
        .fill(ink(if selected { "#ffffff0f" } else { "#00000000" }))
        .border(1.0, ink(if selected { "#ffffff24" } else { "#00000000" }))
        .border_layout()
        .role("button")
        .focusable(true)
        .label(format!(
            "{title}{}",
            if selected { " (selected)" } else { "" }
        ))
        .hover(ink("#ffffff0a"))
        .on_press_enter(move |s: &mut S| {
            let c = s.cloud_mut();
            pick(c);
            if close {
                c.picker_open = false;
            }
        })
        .child(
            text(title)
                .min_w(0.0)
                .truncate()
                .font(rune::tok::TextStyle::new(10.5, 500.0))
                .color(ink(if selected { "#f4f4f5" } else { "#d4d4d8" })),
        )
        .child(
            text(caption)
                .min_w(0.0)
                .truncate()
                .font(rune::tok::TextStyle::new(8.5, 400.0))
                .color(ink("#71717a")),
        )
}

fn quick_send<S: CloudHost + 'static>(s: &CloudState) -> El {
    let configured = s.status.as_ref().is_some_and(|status| status.configured);
    let mut body = col().key("cloud-send").w_full().gap(7.0);
    body = body.child(
        row()
            .w_full()
            .items_center()
            .gap(6.0)
            .child(section_text("Send to cloud"))
            .child(rune::el().grow(1.0))
            .child(icon_el(12.0, crate::icons::cloud(12.0, ink("#52525b")))),
    );
    body = body.child(
        row()
            .key("cloud-kind-picker")
            .w_full()
            .items_center()
            .gap(2.0)
            .child(scope_button::<S>(
                s,
                CloudKind::Chat,
                "cloud-kind-chat",
                "Chat",
            ))
            .child(scope_button::<S>(
                s,
                CloudKind::Workspace,
                "cloud-kind-workspace",
                "Workspace",
            ))
            .child(scope_button::<S>(
                s,
                CloudKind::Group,
                "cloud-kind-group",
                "Group",
            )),
    );
    let (title, caption) = selection_summary(s);
    body = body.child(
        row()
            .key("cloud-picker-open")
            .w_full()
            .items_center()
            .gap(6.0)
            .radius(8.0)
            .px(9.0)
            .py(6.0)
            .fill(ink("#08080a"))
            .border(1.0, ink("#ffffff14"))
            .border_layout()
            .role("button")
            .focusable(true)
            .label("Choose what to send")
            .hover(ink("#ffffff0a"))
            .on_press_enter(|s: &mut S| {
                let c = s.cloud_mut();
                c.picker_open = true;
                c.picker_search = TextEdit::new("");
                if c.kind == CloudKind::Chat {
                    refresh_board(c);
                }
            })
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(1.0)
                    .child(
                        text(title)
                            .min_w(0.0)
                            .truncate()
                            .font(rune::tok::TextStyle::new(10.5, 500.0))
                            .color(ink("#e4e4e7")),
                    )
                    .child(
                        text(caption)
                            .min_w(0.0)
                            .truncate()
                            .font(rune::tok::TextStyle::new(8.5, 400.0))
                            .color(ink("#71717a")),
                    ),
            )
            .child(icon_el(
                11.0,
                crate::icons::chevron_down(11.0, ink("#71717a")),
            )),
    );
    if let Some(error) = &s.workspaces_error {
        body = body.child(
            text(error.clone())
                .font(rune::tok::TextStyle::new(8.5, 400.0))
                .wrap()
                .color(ink("#fca5a5")),
        );
    } else if s.kind != CloudKind::Group && s.workspaces.is_empty() {
        body = body.child(
            text("No workspaces on this server yet.".to_string())
                .font(rune::tok::TextStyle::new(8.5, 400.0))
                .color(ink("#71717a")),
        );
    } else if s.kind == CloudKind::Group && s.groups.is_empty() {
        body = body.child(
            text("No group projects on this server yet.".to_string())
                .font(rune::tok::TextStyle::new(8.5, 400.0))
                .color(ink("#71717a")),
        );
    }
    body = body.child(
        text_input(&s.task_edit, rune::tok::TextStyle::new(10.5, 400.0))
            .key("cloud-task")
            .label("Task for the cloud")
            .w_full()
            .h(52.0)
            .px(9.0)
            .py(7.0)
            .radius(8.0)
            .fill(ink("#08080a"))
            .border(1.0, ink("#ffffff14"))
            .placeholder(
                if s.kind == CloudKind::Group {
                    "What should the team focus on? (optional)"
                } else {
                    "What should the cloud finish? (optional)"
                },
                ink("#52525b"),
            )
            .caret(ink("#f2f2f4"), crate::motion::TEXT_SELECTION)
            .on_edit(move |s: &mut S| &mut s.cloud_mut().task_edit),
    );
    let start_available = s.kind == CloudKind::Group || !s.task_edit.text.trim().is_empty();
    body = body.child(
        row()
            .key("cloud-start-toggle")
            .w_full()
            .items_center()
            .gap(6.0)
            .radius(7.0)
            .px(7.0)
            .py(5.0)
            .hover(ink(if start_available {
                "#ffffff08"
            } else {
                "#00000000"
            }))
            .role("switch")
            .checked(s.start_after && start_available)
            .focusable(start_available)
            .label(if s.kind == CloudKind::Group {
                "Resume the cloud board after import"
            } else {
                "Start on cloud after import"
            })
            .on_press_enter(move |s: &mut S| {
                if start_available {
                    let c = s.cloud_mut();
                    c.start_after = !c.start_after;
                }
            })
            .child(
                rune::el()
                    .size(20.0, 11.0)
                    .radius(6.0)
                    .fill(ink(if s.start_after && start_available {
                        "#6ee7b7"
                    } else {
                        "#3f3f46"
                    }))
                    .child(
                        rune::el()
                            .size(7.0, 7.0)
                            .radius(3.5)
                            .absolute(
                                if s.start_after && start_available {
                                    11.0
                                } else {
                                    2.0
                                },
                                2.0,
                            )
                            .fill(ink(if s.start_after && start_available {
                                "#052e22"
                            } else {
                                "#a1a1aa"
                            })),
                    ),
            )
            .child(
                text(if s.kind == CloudKind::Group {
                    "Resume board after import".to_string()
                } else {
                    "Start on cloud after import".to_string()
                })
                .grow(1.0)
                .font(rune::tok::TextStyle::new(9.5, 500.0))
                .color(ink(if start_available {
                    "#e4e4e7"
                } else {
                    "#52525b"
                })),
            )
            .child(
                text(if !start_available {
                    "task needed".to_string()
                } else if s.start_after {
                    "on".to_string()
                } else {
                    "off".to_string()
                })
                .font(rune::tok::TextStyle::new(8.5, 600.0).mono())
                .color(ink("#71717a")),
            ),
    );
    if s.kind == CloudKind::Group {
        body = body.child(
            text(
                "The local board pauses first; the current item may finish before upload."
                    .to_string(),
            )
            .wrap()
            .font(rune::tok::TextStyle::new(8.5, 400.0))
            .color(ink("#52525b")),
        );
    } else if s.kind == CloudKind::Workspace && !s.task_edit.text.trim().is_empty() {
        body = body.child(
            text("A task opens a new cloud chat in this workspace and runs it there.".to_string())
                .wrap()
                .font(rune::tok::TextStyle::new(8.5, 400.0))
                .color(ink("#52525b")),
        );
    }
    let run_blocking = s.status.as_ref().is_some_and(|status| {
        status
            .runs
            .iter()
            .any(|run| run.running && (s.kind == CloudKind::Workspace || run.chat_id == s.chat_id))
    });
    let ready_scope = match s.kind {
        CloudKind::Chat | CloudKind::Workspace => !s.workspace_id.trim().is_empty(),
        CloudKind::Group => !s.group_id.trim().is_empty(),
    };
    let ready = configured
        && ready_scope
        && !s.sending
        && !run_blocking
        && s.pulling.is_none()
        && s.applying.is_none();
    let label = if !configured {
        "Connect cloud"
    } else if s.sending {
        "Sending…"
    } else if run_blocking {
        "Stop the chat first"
    } else if s.kind == CloudKind::Group {
        if s.start_after {
            "Send & resume"
        } else {
            "Send board"
        }
    } else if !s.task_edit.text.trim().is_empty() && s.start_after {
        "Send & start"
    } else if s.kind == CloudKind::Workspace || s.chat_id.trim().is_empty() {
        "Send workspace"
    } else {
        "Send chat"
    };
    let label_color = if ready { "#09090b" } else { "#52525b" };
    body = body.child(
        row()
            .key("cloud-sendrow")
            .w_full()
            .items_center()
            .justify_center()
            .py(8.0)
            .radius(8.0)
            .fill(ink(if ready { "#f4f4f5" } else { "#ffffff0d" }))
            .role("button")
            .focusable(true)
            .label(label.to_string())
            .hover(ink(if ready { "#ffffff" } else { "#ffffff0d" }))
            .on_press_enter(move |s: &mut S| {
                let c = s.cloud_mut();
                if !c.status.as_ref().is_some_and(|status| status.configured) {
                    c.settings_open = true;
                } else if ready {
                    send_cloud(c);
                }
            })
            .child(
                text(label.to_string())
                    .key("cloud-send-button")
                    .font(rune::tok::TextStyle::new(10.5, 600.0))
                    .color(ink(label_color)),
            ),
    );
    if let Some(notice) = &s.notice {
        body = body.child(
            text(notice.clone())
                .key("cloud-notice")
                .font(rune::tok::TextStyle::new(9.0, 400.0))
                .wrap()
                .color(ink("#a1a1aa")),
        );
    }
    body
}

fn handoff_action<S: CloudHost + 'static>(
    s: &CloudState,
    handoff: &CloudHandoff,
    key: String,
    label: &str,
    primary: bool,
) -> Option<El> {
    let state = handoff.state();
    let action: Option<CloudAction<S>> = match state.as_str() {
        "failed" | "staged" => {
            let id = handoff.id.clone();
            Some(Box::new(move |s: &mut S| {
                retry_handoff(s.cloud_mut(), &id);
            }))
        }
        "sent" | "imported" | "done" | "stopped" | "paused"
            if handoff.pulled_at.is_empty() && !handoff.remote_run =>
        {
            if !s.status.as_ref().is_some_and(|status| status.configured) {
                Some(Box::new(|s: &mut S| {
                    s.cloud_mut().settings_open = true;
                }))
            } else {
                let id = handoff.id.clone();
                Some(Box::new(move |s: &mut S| {
                    pull_handoff(s.cloud_mut(), &id, false);
                }))
            }
        }
        "received" | "sent" | "imported" | "done" | "running"
            if !crate::transport::is_remote_backend() =>
        {
            let item = handoff.clone();
            Some(Box::new(move |s: &mut S| {
                open_on_cloud(s.cloud_mut(), &item);
            }))
        }
        _ => None,
    };
    action.map(|action| {
        small_button(key.as_str(), label, primary, move |s: &mut S| {
            action(s);
        })
    })
}

fn handoff_card<S: CloudHost + 'static>(s: &CloudState, h: &CloudHandoff) -> El {
    let state = h.state();
    let (_, fg) = h.chip();
    let id = h.id.clone();
    let mut body = col()
        .key(format!("cloud-handoff-{id}"))
        .w_full()
        .gap(4.0)
        .radius(9.0)
        .fill(ink("#0c0c0e"))
        .border(1.0, ink("#ffffff0d"))
        .border_layout()
        .px(9.0)
        .py(7.0);
    let open_id = id.clone();
    body = body.child(
        row()
            .w_full()
            .items_center()
            .gap(5.0)
            .role("button")
            .focusable(true)
            .label(format!("Open {}", h.label()))
            .on_press_enter(move |s: &mut S| {
                let c = s.cloud_mut();
                c.selected_handoff = Some(open_id.clone());
                c.activity_open = true;
                c.pull_error = None;
                c.pull_notice = None;
            })
            .child(connection_dot(
                state_color(&state),
                &format!("cloud-handoff-{id}-dot"),
            ))
            .child(
                text(h.label())
                    .key(format!("cloud-handoff-{id}-title"))
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate()
                    .font(rune::tok::TextStyle::new(10.0, 550.0))
                    .color(ink("#e4e4e7")),
            )
            .child(state_chip(h)),
    );
    body = body.child(
        row()
            .w_full()
            .items_center()
            .gap(5.0)
            .child(
                text(match h.kind.as_str() {
                    "group" => "Group".to_string(),
                    "workspace" => "Workspace".to_string(),
                    _ => "Chat".to_string(),
                })
                .font(rune::tok::TextStyle::new(8.5, 500.0))
                .color(ink("#71717a")),
            )
            .child(
                text(h.branch.clone())
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate()
                    .font(rune::tok::TextStyle::new(8.5, 400.0).mono())
                    .color(ink("#52525b")),
            )
            .child(
                text(format_time(&h.updated))
                    .font(rune::tok::TextStyle::new(8.5, 400.0))
                    .color(ink("#52525b")),
            ),
    );
    if !h.error.is_empty() {
        body = body.child(
            text(h.error.clone())
                .key(format!("cloud-handoff-{id}-error"))
                .wrap()
                .font(rune::tok::TextStyle::new(8.5, 400.0))
                .color(ink("#fca5a5")),
        );
    } else if !h.return_note.is_empty() {
        body = body.child(
            text(h.return_note.clone())
                .key(format!("cloud-handoff-{id}-return-note"))
                .wrap()
                .font(rune::tok::TextStyle::new(8.5, 400.0))
                .color(ink("#6ee7b7")),
        );
    } else if state == "running" {
        body = body.child(
            text("Cloud run in progress".to_string())
                .font(rune::tok::TextStyle::new(8.5, 400.0))
                .color(ink(fg)),
        );
    }
    let action = if h.is_active() {
        Some(small_button(
            format!("cloud-handoff-{id}-view"),
            "View",
            false,
            {
                let id = id.clone();
                move |s: &mut S| {
                    let c = s.cloud_mut();
                    c.selected_handoff = Some(id.clone());
                    c.activity_open = true;
                }
            },
        ))
    } else if h.state() == "failed" || h.state() == "staged" {
        handoff_action::<S>(s, h, format!("cloud-retry-{id}"), "Retry", true)
    } else if !h.pulled_at.is_empty() {
        Some(small_button(
            format!("cloud-open-{id}"),
            "Open local",
            false,
            {
                let item = h.clone();
                move |s: &mut S| {
                    s.cloud_mut().requested_open = Some(CloudOpen::for_handoff(&item));
                }
            },
        ))
    } else if h.state() == "sent"
        || h.state() == "imported"
        || h.state() == "done"
        || h.state() == "received"
        || h.state() == "stopped"
        || h.state() == "paused"
    {
        if !crate::transport::is_remote_backend() {
            if h.kind == "group" {
                let id = id.clone();
                Some(small_button(
                    format!("cloud-pull-{id}"),
                    "Review",
                    true,
                    move |s: &mut S| {
                        let c = s.cloud_mut();
                        c.selected_handoff = Some(id.clone());
                        c.activity_open = true;
                    },
                ))
            } else {
                handoff_action::<S>(s, h, format!("cloud-pull-{id}"), "Bring back", true)
            }
        } else {
            Some(small_button(
                format!("cloud-open-{id}"),
                "Open here",
                false,
                {
                    let item = h.clone();
                    move |s: &mut S| {
                        let c = s.cloud_mut();
                        c.requested_open = Some(CloudOpen::for_handoff(&item));
                        c.activity_open = false;
                    }
                },
            ))
        }
    } else {
        None
    };
    if let Some(action) = action {
        body = body.child(action);
    }
    body
}

fn active_handoffs<S: CloudHost + 'static>(s: &CloudState) -> El {
    let active: Vec<&CloudHandoff> = s.handoffs.iter().filter(|h| h.is_active()).collect();
    let mut body = col().key("cloud-active").w_full().gap(5.0);
    body = body.child(
        row()
            .w_full()
            .items_center()
            .gap(5.0)
            .child(section_text("Active"))
            .child(
                text(active.len().to_string())
                    .font(rune::tok::TextStyle::new(8.5, 600.0))
                    .color(ink("#71717a")),
            ),
    );
    if active.is_empty() {
        body = body.child(
            text("Nothing running right now.".to_string())
                .font(rune::tok::TextStyle::new(9.0, 400.0))
                .color(ink("#52525b")),
        );
    } else {
        for handoff in active {
            body = body.child(handoff_card::<S>(s, handoff));
        }
    }
    body
}

fn recent_handoffs<S: CloudHost + 'static>(s: &CloudState) -> El {
    let recent: Vec<&CloudHandoff> = s
        .handoffs
        .iter()
        .filter(|handoff| !handoff.is_active())
        .take(6)
        .collect();
    let mut body = col().key("cloud-handoffs").w_full().gap(5.0);
    body = body.child(
        row()
            .w_full()
            .items_center()
            .gap(5.0)
            .child(section_text("Recent"))
            .child(
                text(s.handoffs.len().to_string())
                    .key("cloud-handoffs-count")
                    .font(rune::tok::TextStyle::new(8.5, 600.0))
                    .color(ink("#71717a")),
            )
            .child(rune::el().grow(1.0))
            .child(
                text("View all".to_string())
                    .key("cloud-view-all")
                    .font(rune::tok::TextStyle::new(8.5, 500.0))
                    .color(ink("#a1a1aa"))
                    .role("button")
                    .focusable(true)
                    .label("Open cloud activity")
                    .on_press_enter(|s: &mut S| {
                        let c = s.cloud_mut();
                        c.activity_open = true;
                        c.selected_handoff = None;
                    }),
            ),
    );
    if recent.is_empty() {
        body = body.child(
            col()
                .key("cloud-handoffs-empty")
                .w_full()
                .items_center()
                .gap(5.0)
                .py(14.0)
                .child(icon_el(22.0, crate::icons::cloud(22.0, ink("#3f3f46"))))
                .child(
                    text("No handoffs yet".to_string())
                        .font(rune::tok::TextStyle::new(10.0, 600.0))
                        .color(ink("#a1a1aa")),
                )
                .child(
                    text("Send a chat to move it to the VPS.".to_string())
                        .font(rune::tok::TextStyle::new(8.5, 400.0))
                        .color(ink("#52525b")),
                ),
        );
    } else {
        for handoff in recent {
            body = body.child(handoff_card::<S>(s, handoff));
        }
    }
    if let Some(error) = &s.handoffs_error {
        body = body.child(
            text(error.clone())
                .key("cloud-handoffs-error")
                .wrap()
                .font(rune::tok::TextStyle::new(8.5, 400.0))
                .color(ink("#fca5a5")),
        );
    }
    body
}

/// Full Cloud board for the side panel. Settings and history live in wide
/// sheets so the 248pt rail panel stays a one-click action surface.
pub fn cloud_view<S: CloudHost + 'static>(s: &CloudState) -> El {
    let backend = crate::transport::is_remote_backend();
    let mut root = col()
        .key("cloud-board")
        .w_full()
        .h_full()
        .min_h(0.0)
        .gap(9.0);
    root = root.child(cloud_header::<S>(s));
    let mut body = col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(9.0)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        });
    if backend {
        body = body.child(remote_backend_card::<S>(s));
    } else {
        body = body.child(connection_card::<S>(s));
        body = body.child(quick_send::<S>(s));
    }
    body = body.child(active_handoffs::<S>(s));
    body = body.child(recent_handoffs::<S>(s));
    if let Some(error) = &s.error {
        body = body.child(
            text(error.clone())
                .key("cloud-error")
                .role("alert")
                .live_region(rune::LiveRegion::Assertive)
                .wrap()
                .font(rune::tok::TextStyle::new(9.0, 400.0))
                .color(ink("#f87171")),
        );
    }
    if let Some(error) = &s.sync_error {
        body = body.child(
            text(format!("Live status: {error}"))
                .key("cloud-sync-error")
                .role("status")
                .wrap()
                .font(rune::tok::TextStyle::new(8.5, 400.0))
                .color(ink("#fbbf24")),
        );
    }
    root = root.child(body);
    root
}

fn sheet_card(key: &str, width: f32, height: f32) -> El {
    col()
        .key(key.to_string())
        .w(width)
        .h(height)
        .radius(16.0)
        .fill(ink("#0b0b0e"))
        .border(1.0, ink("#ffffff1f"))
        .border_layout()
        .clip_rounded(16.0)
        .box_shadow(rune::Shadow {
            x: 0.0,
            y: 25.0,
            blur: 50.0,
            spread: -12.0,
            color: rune::Color {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.5,
            },
            inset: false,
        })
        .transition(crate::motion::modal_enter())
}

fn sheet_backdrop<S: CloudHost + 'static>(close: impl Fn(&mut S) + 'static) -> El {
    rune::el()
        .key("cloud-backdrop")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(rune::Color {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.7,
        })
        .backdrop_blur(10.0)
        .transition(crate::motion::backdrop_enter())
        .role("button")
        .focusable(true)
        .label("Close dialog")
        .on_press_enter(close)
}

pub fn cloud_setup_sheet<S: CloudHost + 'static>(s: &CloudState, width: f32, height: f32) -> El {
    let card_w = (width - 32.0).clamp(0.0, 560.0);
    let card_h = (height - 40.0).max(240.0);
    let mut body = col().key("cloud-settings").w_full().gap(9.0);
    body = body
        .child(
            row()
                .w_full()
                .items_center()
                .gap(8.0)
                .child(
                    text("Cloud target".to_string())
                        .grow(1.0)
                        .font(rune::tok::TextStyle::new(12.0, 650.0))
                        .color(ink("#f4f4f5")),
                )
                .child(icon_el(13.0, crate::icons::cloud(13.0, ink("#71717a")))),
        )
        .child(
            text(
                "Run Stark on a VPS, then paste its URL and a device token here. Tailscale is the easiest private path."
                    .to_string(),
            )
            .wrap()
            .font(rune::tok::TextStyle::new(9.5, 400.0))
            .color(ink("#71717a")),
        )
        .child(
            text("URL".to_string())
                .font(rune::tok::TextStyle::new(8.5, 650.0))
                .color(ink("#71717a")),
        )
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
        .child(
            text("Pairing token".to_string())
                .font(rune::tok::TextStyle::new(8.5, 650.0))
                .color(ink("#71717a")),
        )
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
                    if s.status.as_ref().is_some_and(|status| status.has_token) {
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
                .child(small_button(
                    "cloud-config-save",
                    if s.testing { "Working…" } else { "Save" },
                    true,
                    |s: &mut S| save_cloud_config(s.cloud_mut()),
                ))
                .child(small_button(
                    "cloud-config-test",
                    "Test",
                    false,
                    |s: &mut S| test_cloud_config(s.cloud_mut()),
                ))
                .child(rune::el().grow(1.0))
                .child(
                    text(
                        if s.status.as_ref().is_some_and(|status| status.has_token) {
                            "token saved"
                        } else {
                            "token missing"
                        }
                        .to_string(),
                    )
                    .font(rune::tok::TextStyle::new(8.5, 400.0))
                    .color(ink("#52525b")),
                ),
        );
    if let Some(note) = &s.config_note {
        body = body.child(
            text(note.clone())
                .key("cloud-config-note")
                .wrap()
                .font(rune::tok::TextStyle::new(9.0, 400.0))
                .color(ink("#6ee7b7")),
        );
    }
    if let Some(error) = &s.config_error {
        body = body.child(
            text(error.clone())
                .key("cloud-config-error")
                .role("alert")
                .wrap()
                .font(rune::tok::TextStyle::new(9.0, 400.0))
                .color(ink("#f87171")),
        );
    }
    if let Some(status) = &s.status {
        body = body.child(
            text(format!(
                "{} · source {} · {} running / {}",
                status.origin,
                status.source,
                status.runs.len(),
                status.cap
            ))
            .font(rune::tok::TextStyle::new(8.5, 400.0).mono())
            .color(ink("#71717a")),
        );
        if status.configured {
            body = body.child(
                text(format!(
                    "{} · token {}",
                    status.url,
                    if status.has_token { "saved" } else { "missing" }
                ))
                .wrap()
                .font(rune::tok::TextStyle::new(8.5, 400.0).mono())
                .color(ink("#52525b")),
            );
        }
    }
    body = body.child(
        text(
            "The token is stored under .deep_agents/secrets and is never written into a handoff."
                .to_string(),
        )
        .wrap()
        .font(rune::tok::TextStyle::new(8.5, 400.0))
        .color(ink("#52525b")),
    );
    let card = sheet_card("cloud-setup-card", card_w, card_h)
        .modal(true, |s: &mut S| {
            s.cloud_mut().settings_open = false;
        })
        .child(
            row()
                .w_full()
                .items_center()
                .gap(8.0)
                .child(
                    text("Cloud setup".to_string())
                        .grow(1.0)
                        .font(rune::tok::TextStyle::new(16.0, 650.0))
                        .color(ink("#fafafa")),
                )
                .child(icon_button(
                    "cloud-setup-close",
                    "Close cloud setup",
                    crate::icons::x(13.0, ink("#a1a1aa")),
                    |s: &mut S| s.cloud_mut().settings_open = false,
                )),
        )
        .child(
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(rune::ScrollSpec {
                    stick_bottom: false,
                })
                .child(body),
        );
    rune::el()
        .key("cloud-setup-overlay")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .px(16.0)
        .py(16.0)
        .child(sheet_backdrop(|s: &mut S| {
            s.cloud_mut().settings_open = false
        }))
        .child(card)
}

fn timeline_row(label: &str, detail: &str, color: &'static str) -> El {
    row()
        .w_full()
        .items_start()
        .gap(7.0)
        .child(
            rune::el()
                .size(6.0, 6.0)
                .radius(3.0)
                .mt(4.0)
                .fill(ink(color)),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(
                    text(label.to_string())
                        .font(rune::tok::TextStyle::new(9.5, 550.0))
                        .color(ink("#d4d4d8")),
                )
                .child(
                    text(detail.to_string())
                        .wrap()
                        .font(rune::tok::TextStyle::new(8.5, 400.0).mono())
                        .color(ink("#71717a")),
                ),
        )
}

fn handoff_detail<S: CloudHost + 'static>(s: &CloudState, h: &CloudHandoff) -> El {
    let state = h.state();
    let mut body = col().w_full().gap(9.0);
    body = body.child(
        row()
            .w_full()
            .items_center()
            .gap(6.0)
            .child(small_button(
                "cloud-activity-back",
                "Back",
                false,
                |s: &mut S| s.cloud_mut().selected_handoff = None,
            ))
            .child(
                text(h.label())
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate()
                    .font(rune::tok::TextStyle::new(14.0, 650.0))
                    .color(ink("#fafafa")),
            )
            .child(state_chip(h)),
    );
    body = body.child(
        text(format!(
            "{} · {}",
            match h.kind.as_str() {
                "group" => "Group project",
                "workspace" => "Whole workspace",
                _ => "Chat",
            },
            h.branch
        ))
        .wrap()
        .font(rune::tok::TextStyle::new(9.0, 400.0).mono())
        .color(ink("#71717a")),
    );
    let mut facts = col().w_full().gap(3.0);
    facts = facts
        .child(fact_row("Workspace", h.workspace_id.clone()))
        .child(fact_row("Chats", h.chats.to_string()))
        .child(fact_row("Updated", format_time(&h.updated)));
    if !h.remote_checked_at.is_empty() {
        facts = facts.child(fact_row("Cloud check", format_time(&h.remote_checked_at)));
    }
    if !h.workspace_mode.is_empty() {
        facts = facts.child(fact_row("Transfer", h.workspace_mode.clone()));
    }
    if !h.task.is_empty() {
        facts = facts.child(fact_row("Task", h.task.clone()));
    }
    body = body.child(facts);
    body = body.child(
        col()
            .w_full()
            .gap(5.0)
            .radius(10.0)
            .fill(ink("#ffffff04"))
            .border(1.0, ink("#ffffff0c"))
            .border_layout()
            .px(10.0)
            .py(8.0)
            .child(section_text("Timeline"))
            .child(timeline_row(
                "Prepared",
                "Package is ready to move.",
                if matches!(state.as_str(), "queued" | "preparing") {
                    "#fbbf24"
                } else {
                    "#6ee7b7"
                },
            ))
            .child(timeline_row(
                "Uploaded",
                if h.status == "staged" {
                    "No target configured; package kept locally."
                } else {
                    "Package accepted by the VPS."
                },
                if h.status == "staged" {
                    "#fbbf24"
                } else if matches!(state.as_str(), "queued" | "preparing" | "uploading") {
                    "#52525b"
                } else {
                    "#6ee7b7"
                },
            ))
            .child(timeline_row(
                "Cloud run",
                if h.remote_run {
                    "Running on the VPS."
                } else if h.remote_state == "stopped" {
                    "Stopped on the cloud."
                } else if !h.run_error.is_empty() {
                    h.run_error.as_str()
                } else if h.run_id.is_empty() {
                    "Imported; no task started."
                } else {
                    "The cloud run has finished."
                },
                if h.remote_run {
                    "#7dd3fc"
                } else if !h.run_error.is_empty() {
                    "#f87171"
                } else {
                    "#6ee7b7"
                },
            ))
            .child(timeline_row(
                "Returned",
                if h.pulled_at.is_empty() {
                    "Not brought back yet."
                } else {
                    h.return_note.as_str()
                },
                if h.pulled_at.is_empty() {
                    "#52525b"
                } else {
                    "#6ee7b7"
                },
            )),
    );
    if !h.return_branch.is_empty() || !h.return_path.is_empty() {
        let mut returned = col()
            .w_full()
            .gap(3.0)
            .radius(9.0)
            .fill(ink("#6ee7b70a"))
            .border(1.0, ink("#6ee7b730"))
            .border_layout()
            .px(9.0)
            .py(7.0)
            .child(
                text("Returned work".to_string())
                    .font(rune::tok::TextStyle::new(9.5, 600.0))
                    .color(ink("#6ee7b7")),
            );
        if !h.return_branch.is_empty() {
            returned = returned.child(
                text(h.return_branch.clone())
                    .font(rune::tok::TextStyle::new(8.5, 400.0).mono())
                    .color(ink("#a7f3d0")),
            );
        }
        if !h.return_stat.is_empty() {
            returned = returned.child(
                text(h.return_stat.clone())
                    .wrap()
                    .font(rune::tok::TextStyle::new(8.0, 400.0).mono())
                    .color(ink("#a1a1aa")),
            );
        }
        if !h.return_path.is_empty() {
            let path = h.return_path.clone();
            returned = returned.child(
                text(path.clone())
                    .wrap()
                    .font(rune::tok::TextStyle::new(8.5, 400.0).mono())
                    .color(ink("#71717a")),
            );
            returned = returned.child(
                text("Copy path".to_string())
                    .key(format!("cloud-copy-return-{}", h.id))
                    .role("button")
                    .focusable(true)
                    .label("Copy the returned work path")
                    .px(6.0)
                    .py(2.0)
                    .radius(5.0)
                    .fill(ink("#ffffff08"))
                    .font(rune::tok::TextStyle::new(8.5, 500.0))
                    .color(ink("#d4d4d8"))
                    .on_press_tx_enter(move |_s: &mut S, tx: &mut rune::Tx| {
                        tx.copy(path.clone());
                    }),
            );
        }
        if !h.return_branch.is_empty() && !h.return_note.contains("Merged ") {
            if s.applying.as_deref() == Some(h.id.as_str()) {
                returned = returned.child(
                    text("Merging into the live branch…".to_string())
                        .font(rune::tok::TextStyle::new(8.5, 500.0))
                        .color(ink("#fbbf24")),
                );
            } else {
                let id = h.id.clone();
                returned = returned.child(small_button(
                    "cloud-merge-return",
                    "Merge into current branch",
                    false,
                    move |s: &mut S| {
                        s.cloud_mut().pending_merge = Some(id.clone());
                    },
                ));
            }
        }
        body = body.child(returned);
    }
    if !h.error.is_empty() {
        body = body.child(
            text(h.error.clone())
                .key(format!("cloud-handoff-{}-error", h.id))
                .role("alert")
                .live_region(rune::LiveRegion::Assertive)
                .wrap()
                .font(rune::tok::TextStyle::new(9.0, 400.0))
                .color(ink("#f87171")),
        );
    }
    if !h.run_error.is_empty() && h.error.is_empty() {
        body = body.child(
            text(h.run_error.clone())
                .key(format!("cloud-handoff-{}-run-error", h.id))
                .wrap()
                .font(rune::tok::TextStyle::new(9.0, 400.0))
                .color(ink("#fca5a5")),
        );
    }
    if let Some(error) = &s.pull_error {
        body = body.child(
            text(error.clone())
                .key("cloud-pull-error")
                .role("alert")
                .wrap()
                .font(rune::tok::TextStyle::new(9.0, 400.0))
                .color(ink("#f87171")),
        );
    }
    if let Some(note) = &s.pull_notice {
        body = body.child(
            text(note.clone())
                .key("cloud-pull-notice")
                .role("status")
                .live_region(rune::LiveRegion::Polite)
                .wrap()
                .font(rune::tok::TextStyle::new(9.0, 400.0))
                .color(ink("#6ee7b7")),
        );
    }
    let mut actions = row().w_full().items_center().gap(5.0);
    if s.pulling.as_deref() == Some(h.id.as_str()) {
        actions = actions.child(
            text("Bringing work back…".to_string())
                .key("cloud-pull-progress")
                .font(rune::tok::TextStyle::new(9.5, 500.0))
                .color(ink("#fbbf24")),
        );
    } else {
        if !crate::transport::is_remote_backend()
            && matches!(h.state().as_str(), "imported" | "done" | "running")
        {
            let item = h.clone();
            actions = actions.child(small_button(
                "cloud-open-detail",
                "Open on cloud",
                false,
                move |s: &mut S| open_on_cloud(s.cloud_mut(), &item),
            ));
        }
        if !h.pulled_at.is_empty() {
            let item = h.clone();
            actions = actions.child(small_button(
                "cloud-open-returned",
                if h.kind == "chat" {
                    "Open local chat"
                } else {
                    "Open local"
                },
                true,
                move |s: &mut S| {
                    let c = s.cloud_mut();
                    c.requested_open = Some(CloudOpen::for_handoff(&item));
                    c.activity_open = false;
                },
            ));
        } else if matches!(
            h.state().as_str(),
            "imported" | "done" | "received" | "sent" | "running"
        ) && h.remote_run
        {
            if s.stopping.as_deref() == Some(h.id.as_str()) {
                actions = actions.child(
                    text("Stopping on cloud…".to_string())
                        .font(rune::tok::TextStyle::new(8.5, 500.0))
                        .color(ink("#fbbf24")),
                );
            } else {
                let id = h.id.clone();
                actions = actions.child(small_button(
                    "cloud-stop-detail",
                    "Stop cloud run",
                    false,
                    move |s: &mut S| stop_handoff(s.cloud_mut(), &id),
                ));
            }
        } else if !crate::transport::is_remote_backend()
            && matches!(
                h.state().as_str(),
                "imported" | "done" | "received" | "sent" | "stopped" | "paused"
            )
        {
            let id = h.id.clone();
            let group = h.kind == "group";
            actions = actions.child(small_button(
                "cloud-pull-detail",
                if group {
                    "Bring board back"
                } else {
                    "Bring back"
                },
                true,
                move |s: &mut S| {
                    if group {
                        s.cloud_mut().pending_pull = Some(id.clone());
                    } else {
                        pull_handoff(s.cloud_mut(), &id, false);
                    }
                },
            ));
            if h.kind == "chat" && h.chats > 0 {
                let id = h.id.clone();
                actions = actions.child(small_button(
                    "cloud-pull-replace",
                    "Replace local",
                    false,
                    move |s: &mut S| {
                        s.cloud_mut().pending_replace = Some(id.clone());
                    },
                ));
            }
        }
        if !crate::transport::is_remote_backend()
            && matches!(h.state().as_str(), "failed" | "staged")
        {
            let id = h.id.clone();
            actions = actions.child(small_button(
                "cloud-retry-detail",
                "Retry",
                true,
                move |s: &mut S| retry_handoff(s.cloud_mut(), &id),
            ));
        }
    }
    body = body.child(actions);
    if s.pending_pull.as_deref() == Some(h.id.as_str()) {
        let id = h.id.clone();
        body = body.child(
            col()
                .w_full()
                .gap(5.0)
                .radius(9.0)
                .fill(ink("#7f1d1d22"))
                .border(1.0, ink("#f8717133"))
                .border_layout()
                .px(9.0)
                .py(7.0)
                .child(
                    text("Bring the cloud board back?".to_string())
                        .wrap()
                        .font(rune::tok::TextStyle::new(9.0, 600.0))
                        .color(ink("#fca5a5")),
                )
                .child(
                    text(
                        "The previous local board moves to Trash and the returned board is rebased onto its review worktree."
                            .to_string(),
                    )
                    .wrap()
                    .font(rune::tok::TextStyle::new(8.5, 400.0))
                    .color(ink("#71717a")),
                )
                .child(
                    row()
                        .items_center()
                        .gap(5.0)
                        .child(small_button(
                            "cloud-pull-confirm",
                            "Bring back",
                            true,
                            {
                                let id = id.clone();
                                move |s: &mut S| pull_handoff(s.cloud_mut(), &id, false)
                            },
                        ))
                        .child(small_button(
                            "cloud-pull-cancel",
                            "Cancel",
                            false,
                            |s: &mut S| s.cloud_mut().pending_pull = None,
                        )),
                ),
        );
    }
    if s.pending_merge.as_deref() == Some(h.id.as_str()) {
        let id = h.id.clone();
        body = body.child(
            col()
                .w_full()
                .gap(5.0)
                .radius(9.0)
                .fill(ink("#ffffff08"))
                .border(1.0, ink("#ffffff1a"))
                .border_layout()
                .px(9.0)
                .py(7.0)
                .child(
                    text("Merge the returned branch into the live working tree?".to_string())
                        .wrap()
                        .font(rune::tok::TextStyle::new(9.0, 500.0))
                        .color(ink("#e4e4e7")),
                )
                .child(
                    text("The live tree must be clean. This creates a merge commit.".to_string())
                        .wrap()
                        .font(rune::tok::TextStyle::new(8.5, 400.0))
                        .color(ink("#71717a")),
                )
                .child(
                    row()
                        .items_center()
                        .gap(5.0)
                        .child(small_button("cloud-merge-confirm", "Merge", true, {
                            let id = id.clone();
                            move |s: &mut S| apply_return(s.cloud_mut(), &id)
                        }))
                        .child(small_button(
                            "cloud-merge-cancel",
                            "Cancel",
                            false,
                            |s: &mut S| s.cloud_mut().pending_merge = None,
                        )),
                ),
        );
    }
    if s.pending_replace.as_deref() == Some(h.id.as_str()) {
        body = body.child(
            col()
                .w_full()
                .gap(5.0)
                .radius(9.0)
                .fill(ink("#7f1d1d22"))
                .border(1.0, ink("#f8717133"))
                .border_layout()
                .px(9.0)
                .py(7.0)
                .child(
                    text("Replace the local chat history with the cloud copy?".to_string())
                        .wrap()
                        .font(rune::tok::TextStyle::new(9.0, 500.0))
                        .color(ink("#fca5a5")),
                )
                .child(
                    row()
                        .items_center()
                        .gap(5.0)
                        .child(small_button(
                            "cloud-replace-confirm",
                            "Replace",
                            true,
                            |s: &mut S| {
                                let c = s.cloud_mut();
                                if let Some(id) = c.pending_replace.clone() {
                                    pull_handoff(c, &id, true);
                                }
                            },
                        ))
                        .child(small_button(
                            "cloud-replace-cancel",
                            "Cancel",
                            false,
                            |s: &mut S| s.cloud_mut().pending_replace = None,
                        )),
                ),
        );
    }
    body
}

fn filter_matches(filter: CloudActivityFilter, handoff: &CloudHandoff) -> bool {
    match filter {
        CloudActivityFilter::All => true,
        CloudActivityFilter::Active => handoff.is_active(),
        CloudActivityFilter::Attention => handoff.needs_attention(),
        CloudActivityFilter::Returned => !handoff.pulled_at.is_empty(),
    }
}

fn activity_filter_chip<S: CloudHost + 'static>(
    s: &CloudState,
    filter: CloudActivityFilter,
    key: &str,
) -> El {
    let selected = s.activity_filter == filter;
    let count = s
        .handoffs
        .iter()
        .filter(|handoff| filter_matches(filter, handoff))
        .count();
    let label = if filter == CloudActivityFilter::All {
        filter.label().to_string()
    } else {
        format!("{} {count}", filter.label())
    };
    text(label.clone())
        .key(key.to_string())
        .role("tab")
        .focusable(true)
        .label(format!(
            "Filter cloud activity: {label}{}",
            if selected { " (selected)" } else { "" }
        ))
        .px(7.0)
        .py(4.0)
        .radius(6.0)
        .font(rune::tok::TextStyle::new(9.0, 550.0))
        .fill(ink(if selected { "#ffffff14" } else { "#00000000" }))
        .border(1.0, ink(if selected { "#ffffff1f" } else { "#00000000" }))
        .border_layout()
        .color(ink(if selected { "#f4f4f5" } else { "#71717a" }))
        .on_press_enter(move |s: &mut S| {
            s.cloud_mut().activity_filter = filter;
        })
}

fn fact_row(label: &str, value: String) -> El {
    row()
        .w_full()
        .items_start()
        .gap(8.0)
        .child(
            text(label.to_string())
                .w(70.0)
                .font(rune::tok::TextStyle::new(8.5, 500.0))
                .color(ink("#52525b")),
        )
        .child(
            text(value)
                .grow(1.0)
                .min_w(0.0)
                .wrap()
                .font(rune::tok::TextStyle::new(9.0, 400.0).mono())
                .color(ink("#d4d4d8")),
        )
}

pub fn cloud_activity_sheet<S: CloudHost + 'static>(s: &CloudState, width: f32, height: f32) -> El {
    let card_w = (width - 32.0).clamp(0.0, 720.0);
    let card_h = (height - 40.0).clamp(260.0, 680.0);
    let mut body = col().w_full().gap(7.0);
    if let Some(id) = &s.selected_handoff {
        if let Some(handoff) = s.handoffs.iter().find(|handoff| &handoff.id == id) {
            body = body.child(handoff_detail::<S>(s, handoff));
        } else {
            body = body.child(
                text("That handoff is no longer available.".to_string())
                    .font(rune::tok::TextStyle::new(9.0, 400.0))
                    .color(ink("#71717a")),
            );
        }
    } else {
        let filtered_count = s
            .handoffs
            .iter()
            .filter(|handoff| filter_matches(s.activity_filter, handoff))
            .count();
        body = body.child(
            row()
                .key("cloud-activity-filters")
                .w_full()
                .items_center()
                .gap(2.0)
                .child(activity_filter_chip::<S>(
                    s,
                    CloudActivityFilter::All,
                    "cloud-filter-all",
                ))
                .child(activity_filter_chip::<S>(
                    s,
                    CloudActivityFilter::Active,
                    "cloud-filter-active",
                ))
                .child(activity_filter_chip::<S>(
                    s,
                    CloudActivityFilter::Attention,
                    "cloud-filter-attention",
                ))
                .child(activity_filter_chip::<S>(
                    s,
                    CloudActivityFilter::Returned,
                    "cloud-filter-returned",
                ))
                .child(rune::el().grow(1.0))
                .child(
                    text(format!("{filtered_count} / {}", s.handoffs.len()))
                        .key("cloud-filter-count")
                        .font(rune::tok::TextStyle::new(9.0, 500.0))
                        .color(ink("#71717a")),
                ),
        );
        let active: Vec<&CloudHandoff> = s
            .handoffs
            .iter()
            .filter(|handoff| s.activity_filter == CloudActivityFilter::All && handoff.is_active())
            .collect();
        let recent: Vec<&CloudHandoff> = s
            .handoffs
            .iter()
            .filter(|handoff| match s.activity_filter {
                CloudActivityFilter::All => !handoff.is_active(),
                filter => filter_matches(filter, handoff),
            })
            .collect();
        let empty = active.is_empty() && recent.is_empty();
        if empty {
            body = body.child(
                col()
                    .key("cloud-activity-empty")
                    .w_full()
                    .items_center()
                    .gap(5.0)
                    .py(20.0)
                    .child(icon_el(24.0, crate::icons::cloud(24.0, ink("#3f3f46"))))
                    .child(
                        text(if s.handoffs.is_empty() {
                            "No cloud activity yet".to_string()
                        } else {
                            "No handoffs in this filter".to_string()
                        })
                        .font(rune::tok::TextStyle::new(10.5, 600.0))
                        .color(ink("#a1a1aa")),
                    )
                    .child(
                        text("Your handoffs will appear here.".to_string())
                            .font(rune::tok::TextStyle::new(9.0, 400.0))
                            .color(ink("#52525b")),
                    ),
            );
        }
        if s.activity_filter == CloudActivityFilter::All {
            if !active.is_empty() {
                body = body.child(section_text("Active"));
                for handoff in active {
                    body = body.child(handoff_card::<S>(s, handoff));
                }
            }
            if !recent.is_empty() {
                body = body.child(section_text("Recent"));
                for handoff in recent {
                    body = body.child(handoff_card::<S>(s, handoff));
                }
            }
        } else if !empty {
            body = body.child(section_text(s.activity_filter.label()));
            for handoff in recent {
                body = body.child(handoff_card::<S>(s, handoff));
            }
        }
    }
    let card = sheet_card("cloud-activity-card", card_w, card_h)
        .modal(true, |s: &mut S| {
            s.cloud_mut().activity_open = false;
        })
        .child(
            row()
                .w_full()
                .items_center()
                .gap(8.0)
                .child(
                    text("Cloud activity".to_string())
                        .grow(1.0)
                        .font(rune::tok::TextStyle::new(16.0, 650.0))
                        .color(ink("#fafafa")),
                )
                .child(icon_button(
                    "cloud-activity-close",
                    "Close cloud activity",
                    crate::icons::x(13.0, ink("#a1a1aa")),
                    |s: &mut S| s.cloud_mut().activity_open = false,
                )),
        )
        .child(
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(rune::ScrollSpec {
                    stick_bottom: false,
                })
                .child(body),
        );
    rune::el()
        .key("cloud-activity-overlay")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .px(16.0)
        .py(16.0)
        .child(sheet_backdrop(|s: &mut S| {
            s.cloud_mut().activity_open = false
        }))
        .child(card)
}

pub fn cloud_picker_sheet<S: CloudHost + 'static>(s: &CloudState, width: f32, height: f32) -> El {
    let card_w = (width - 32.0).clamp(0.0, 560.0);
    let card_h = (height - 40.0).clamp(260.0, 620.0);
    let search = s.picker_search.text.trim().to_lowercase();
    let matches = |value: &str| search.is_empty() || value.to_lowercase().contains(&search);
    let mut body = col().w_full().gap(7.0);
    body = body.child(
        row()
            .w_full()
            .items_center()
            .gap(8.0)
            .child(
                text(
                    match s.kind {
                        CloudKind::Chat => "Choose a chat",
                        CloudKind::Workspace => "Choose a workspace",
                        CloudKind::Group => "Choose a group",
                    }
                    .to_string(),
                )
                .grow(1.0)
                .font(rune::tok::TextStyle::new(12.0, 650.0))
                .color(ink("#f4f4f5")),
            )
            .child(icon_button(
                "cloud-picker-close",
                "Close picker",
                crate::icons::x(13.0, ink("#a1a1aa")),
                |s: &mut S| s.cloud_mut().picker_open = false,
            )),
    );
    body = body.child(
        text_input(&s.picker_search, rune::tok::TextStyle::new(10.0, 400.0))
            .key("cloud-picker-search")
            .label("Search")
            .single_line()
            .w_full()
            .px(9.0)
            .py(6.0)
            .radius(8.0)
            .fill(ink("#08080a"))
            .border(1.0, ink("#ffffff14"))
            .placeholder("Search…", ink("#52525b"))
            .caret(ink("#f2f2f4"), crate::motion::TEXT_SELECTION)
            .on_edit(move |s: &mut S| &mut s.cloud_mut().picker_search),
    );
    if s.kind == CloudKind::Group {
        if s.groups.is_empty() {
            body = body.child(
                text(
                    s.groups_error
                        .clone()
                        .unwrap_or_else(|| "No group projects yet.".to_string()),
                )
                .wrap()
                .font(rune::tok::TextStyle::new(9.0, 400.0))
                .color(ink("#71717a")),
            );
        }
        for group in &s.groups {
            if !matches(&group.title) && !matches(&group.id) {
                continue;
            }
            let id = group.id.clone();
            body = body.child(picker_row::<S>(
                s,
                format!("cloud-pick-group-{id}"),
                group.title.clone(),
                format!("{} · {}", group.status, group.workspace_path),
                group.id == s.group_id,
                true,
                move |c| c.group_id = id.clone(),
            ));
        }
    } else {
        body = body.child(section_text("Workspace"));
        for workspace in &s.workspaces {
            if !matches(&workspace.name) && !matches(&workspace.id) {
                continue;
            }
            let id = workspace.id.clone();
            let name = workspace.name.clone();
            body = body.child(picker_row::<S>(
                s,
                format!("cloud-pick-ws-{id}"),
                name,
                id.clone(),
                id == s.workspace_id,
                false,
                move |c| {
                    c.workspace_id = id.clone();
                    c.chat_id.clear();
                    refresh_board(c);
                },
            ));
        }
        if s.kind == CloudKind::Chat {
            body = body.child(section_text("Chat"));
            if s.chats.is_empty() {
                body = body.child(
                    text(
                        s.chats_error
                            .clone()
                            .unwrap_or_else(|| "No chats in this workspace.".to_string()),
                    )
                    .wrap()
                    .font(rune::tok::TextStyle::new(9.0, 400.0))
                    .color(ink("#71717a")),
                );
            }
            body = body.child(picker_row::<S>(
                s,
                "cloud-pick-chat-whole".to_string(),
                "Whole workspace".to_string(),
                "Every chat and the work folder".to_string(),
                s.chat_id.trim().is_empty(),
                true,
                |c| c.chat_id.clear(),
            ));
            for chat in &s.chats {
                if !matches(&chat.title) && !matches(&chat.id) {
                    continue;
                }
                let id = chat.id.clone();
                body = body.child(picker_row::<S>(
                    s,
                    format!("cloud-pick-chat-{id}"),
                    chat.title.clone(),
                    id.clone(),
                    chat.id == s.chat_id,
                    true,
                    move |c| c.chat_id = id.clone(),
                ));
            }
        }
    }
    let card = sheet_card("cloud-picker-card", card_w, card_h)
        .modal(true, |s: &mut S| {
            s.cloud_mut().picker_open = false;
        })
        .child(
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(rune::ScrollSpec {
                    stick_bottom: false,
                })
                .child(body),
        );
    rune::el()
        .key("cloud-picker-overlay")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .px(16.0)
        .py(16.0)
        .child(sheet_backdrop(|s: &mut S| {
            s.cloud_mut().picker_open = false
        }))
        .child(col().w_full().h_full().center().child(card))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_card_mounts() {
        let _guard = crate::transport::test_backend_lock();
        crate::transport::set_remote_backend(false);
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
            "cloud-pull-h1",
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
    fn auto_refresh_starts_workers_and_recovers() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let _guard = crate::transport::test_backend_lock();
        crate::transport::set_remote_backend(false);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for _ in 0..20 {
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
                let head = String::from_utf8_lossy(&raw);
                let body = if head.contains("/api/runs/active") {
                    r#"{"running":true,"workspace_path":"D:/work","chat_id":"c1","started_at":"2026-12-02T00:00:00Z"}"#.to_string()
                } else if head.contains("/api/cloud/status") {
                    r#"{"origin":"desk","cap":4,"configured":false,"runs":[]}"#.to_string()
                } else if head.contains("/api/cloud/handoffs") {
                    r#"{"handoffs":[]}"#.to_string()
                } else if head.contains("/api/workspaces") {
                    r#"{"workspaces":[]}"#.to_string()
                } else {
                    r#"{}"#.to_string()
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
            auto: true,
            ..CloudState::default()
        };
        assert!(poll_cloud_state(&mut s, 1.0));
        assert!(s.loading && s.board_loading);
        let mut waited = 0;
        while (s.active.is_none() || s.status.is_none()) && waited < 2000 {
            poll_cloud_state(&mut s, 1.0);
            std::thread::sleep(std::time::Duration::from_millis(10));
            waited += 1;
        }
        assert!(s.active.is_some(), "active run did not load");
        assert!(s.status.is_some(), "status did not load");
        assert!(!s.loading && !s.board_loading);
    }

    #[test]
    fn activity_sheet_offers_filters_and_narrows_the_list() {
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
            handoffs: vec![
                CloudHandoff {
                    id: "running".to_string(),
                    status: "sent".to_string(),
                    remote_state: "running".to_string(),
                    remote_run: true,
                    ..CloudHandoff::default()
                },
                CloudHandoff {
                    id: "failed".to_string(),
                    status: "failed".to_string(),
                    ..CloudHandoff::default()
                },
                CloudHandoff {
                    id: "returned".to_string(),
                    status: "sent".to_string(),
                    pulled_at: "2026-12-02T00:00:00Z".to_string(),
                    ..CloudHandoff::default()
                },
            ],
            ..CloudState::default()
        };
        let mut rt = rune::Runtime::new(
            T { cloud },
            |s: &T, _: &mut rune::Cx<T>| cloud_activity_sheet::<T>(&s.cloud, 1280.0, 900.0),
            (1280.0, 900.0),
            env,
        );
        rt.frame(0.0);
        for key in [
            "cloud-filter-all",
            "cloud-filter-active",
            "cloud-filter-attention",
            "cloud-filter-returned",
        ] {
            assert!(rt.find(key).is_some(), "{key} mounted");
        }
        rt.update(|s, _| s.cloud.activity_filter = CloudActivityFilter::Attention);
        rt.frame(0.0);
        assert!(rt.find("cloud-handoff-failed").is_some());
        assert!(rt.find("cloud-handoff-running").is_none());
        assert!(rt.find("cloud-handoff-returned").is_none());
        rt.update(|s, _| s.cloud.activity_filter = CloudActivityFilter::Returned);
        rt.frame(0.0);
        assert!(rt.find("cloud-handoff-returned").is_some());
        assert!(rt.find("cloud-handoff-failed").is_none());
    }

    #[test]
    fn handoff_state_folds_remote_lifecycle() {
        let mut handoff = CloudHandoff {
            status: "sent".to_string(),
            remote_state: "running".to_string(),
            remote_run: true,
            ..CloudHandoff::default()
        };
        assert_eq!(handoff.state(), "running");
        assert!(handoff.is_active());
        handoff.remote_state = "finished".to_string();
        handoff.remote_run = false;
        assert_eq!(handoff.state(), "done");
        handoff.remote_state = "failed".to_string();
        assert!(handoff.needs_attention());
        handoff.pulled_at = "2026-12-02T00:00:00Z".to_string();
        assert_eq!(handoff.state(), "returned");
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
        let _guard = crate::transport::test_backend_lock();
        crate::transport::set_remote_backend(false);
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
            |s: &T, _: &mut rune::Cx<T>| {
                let mut root = rune::col()
                    .w_full()
                    .h_full()
                    .child(cloud_view::<T>(&s.cloud));
                if s.cloud.settings_open {
                    root = root.child(cloud_setup_sheet::<T>(&s.cloud, 1280.0, 900.0));
                }
                root
            },
            (1280.0, 900.0),
            env,
        );
        rt.frame(0.0);
        for key in [
            "cloud-settings",
            "cloud-url",
            "cloud-token",
            "cloud-kind-group",
            "cloud-picker-open",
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
