//! Group-projects board — port of `GroupProjectModal` list half.
//!
//! Live contract (verified against `stark-server`):
//! `GET /api/groups` → `{projects:[{id,title,status,spent_usd,
//! milestones_done,milestones_total,items_done,items_total,
//! awaiting_approval,goal,…}], scoped}`.
//! Read-only: detail/ops (`pause`/`resume`/`close`) stay server-side until
//! The modal port. Empty board is the honest state when none exist.

use crate::keys::EnterPress;
use chrono::TimeZone;
use rune::{col, row, text, El};

fn ink(hex: &'static str) -> rune::Color {
    rune::color::hex(hex).unwrap_or(rune::Color::BLACK)
}

fn rgba(r: f32, g: f32, b: f32, a: f32) -> rune::Color {
    rune::Color { r, g, b, a }
}

/// One board row. Progress prefers item counts, falls back to milestones.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GroupProject {
    pub id: String,
    pub title: String,
    pub status: String,
    pub done: u64,
    pub total: u64,
    pub waiting: u64,
    pub cycle: i64,
    pub workspace_path: String,
    pub plan_status: String,
    pub plan_review: bool,
    pub recurrence: String,
    pub repeat_active: bool,
    pub start_mode: String,
    pub start_at: Option<f64>,
    pub next_run_at: Option<f64>,
    pub members_count: u64,
    pub spent_usd: Option<f64>,
    pub last_from: String,
    pub last_body: String,
    pub last_kind: String,
    pub last_ts: Option<f64>,
    pub participants: Vec<String>,
    pub active_member: Option<String>,
    pub typing: bool,
    pub standup_minutes: i64,
    pub next_standup_at: Option<f64>,
}

impl GroupProject {
    pub fn is_running(&self) -> bool {
        self.status == "running" || self.status == "planning"
    }

    pub fn can_start(&self) -> bool {
        matches!(
            self.status.as_str(),
            "draft" | "plan_ready" | "scheduled" | "paused" | "blocked"
        )
    }

    pub fn repeat_label(&self) -> String {
        if !self.repeat_active {
            return String::new();
        }
        match self.recurrence.as_str() {
            "daily" => "Daily".to_string(),
            "weekly" => "Weekly".to_string(),
            "monthly" => "Monthly".to_string(),
            _ => String::new(),
        }
    }
}

impl GroupProject {
    pub fn from_json(v: &serde_json::Value) -> Self {
        let u64_of = |k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
        let i64_of = |k: &str| v.get(k).and_then(|x| x.as_i64()).unwrap_or(0);
        let title = v
            .get("title")
            .and_then(|x| x.as_str())
            .map(str::to_string)
            .filter(|t| !t.is_empty())
            .or_else(|| v.get("goal").and_then(|x| x.as_str()).map(str::to_string))
            .unwrap_or_default();
        let (mut done, mut total) = (u64_of("items_done"), u64_of("items_total"));
        if total == 0 {
            done = u64_of("milestones_done");
            total = u64_of("milestones_total");
        }
        Self {
            id: v
                .get("id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            title,
            status: v
                .get("status")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            done,
            total,
            waiting: u64_of("awaiting_approval"),
            cycle: i64_of("cycle"),
            workspace_path: v
                .get("workspace_path")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            plan_status: v
                .get("plan_status")
                .and_then(|x| x.as_str())
                .unwrap_or("none")
                .to_string(),
            plan_review: v
                .get("plan_review")
                .and_then(|x| x.as_bool())
                .unwrap_or(true),
            recurrence: v
                .get("recurrence")
                .and_then(|x| x.as_str())
                .unwrap_or("none")
                .to_string(),
            repeat_active: v
                .get("repeat_active")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            start_mode: v
                .get("start_mode")
                .and_then(|x| x.as_str())
                .unwrap_or("now")
                .to_string(),
            start_at: v.get("start_at").and_then(|x| x.as_f64()),
            next_run_at: v.get("next_run_at").and_then(|x| x.as_f64()),
            members_count: u64_of("members_count"),
            spent_usd: v.get("spent_usd").and_then(|x| x.as_f64()),
            last_from: v
                .get("last_message")
                .and_then(|m| m.get("from"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            last_body: v
                .get("last_message")
                .and_then(|m| m.get("body"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            last_kind: v
                .get("last_message")
                .and_then(|m| m.get("kind"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            last_ts: v
                .get("last_message")
                .and_then(|m| m.get("ts"))
                .and_then(|x| x.as_f64()),
            participants: v
                .get("participants")
                .and_then(|x| x.as_array())
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|value| value.as_str())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            active_member: v
                .get("active_member")
                .and_then(|x| x.as_str())
                .map(str::to_string),
            typing: v.get("typing").and_then(|x| x.as_bool()).unwrap_or(false),
            standup_minutes: i64_of("standup_minutes"),
            next_standup_at: v.get("next_standup_at").and_then(|x| x.as_f64()),
        }
    }

    /// Completion fraction 0..1 (1 when the denominator is unknown-but-done).
    pub fn fraction(&self) -> f32 {
        if self.total == 0 {
            return if self.done > 0 { 1.0 } else { 0.0 };
        }
        (self.done as f32 / self.total as f32).clamp(0.0, 1.0)
    }
}

/// Parsed `/api/groups` list.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ProjectsSnapshot {
    pub projects: Vec<GroupProject>,
    /// Server-side scoping (`fetchGroupProjects(workspaceId)`): a coding
    /// workspace sees only its own folder's projects, everything else sees
    /// them all. The hook only carries the id; the server decides.
    pub scoped: bool,
}

impl ProjectsSnapshot {
    pub fn from_json(v: &serde_json::Value) -> Self {
        Self {
            projects: v
                .get("projects")
                .and_then(|x| x.as_array())
                .map(|a| a.iter().map(GroupProject::from_json).collect())
                .unwrap_or_default(),
            scoped: v.get("scoped").and_then(|x| x.as_bool()).unwrap_or(false),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn fetch(host: &str, port: u16, workspace_id: &str) -> Result<Self, String> {
        // Mirrors `fetchGroupProjects`: server-side scoping, empty = global.
        let path = if workspace_id.trim().is_empty() {
            "/api/groups".to_string()
        } else {
            format!("/api/groups?workspace_id={}", workspace_id.trim())
        };
        let v = crate::transport::get_json(host, port, &path)?;
        Ok(Self::from_json(&v))
    }
}

/// One selectable agent in the create/settings pickers.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ProjectAgentOption {
    pub key: String,
    pub display: String,
    pub description: String,
    pub valid: bool,
}

impl ProjectAgentOption {
    pub fn from_json(v: &serde_json::Value) -> Self {
        Self {
            key: v
                .get("key")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            display: v
                .get("display")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            description: v
                .get("description")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            valid: v.get("valid").and_then(|x| x.as_bool()).unwrap_or(true),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct TrashProject {
    pub folder: String,
    pub id: String,
    pub title: String,
    pub deleted_at: Option<f64>,
    pub workspace_path: String,
}

impl TrashProject {
    pub fn from_json(v: &serde_json::Value) -> Self {
        Self {
            folder: v
                .get("folder")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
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
            deleted_at: v.get("deleted_at").and_then(|x| x.as_f64()),
            workspace_path: v
                .get("workspace_path")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
        }
    }
}

/// The two-step `NewProjectDialog`'s working mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NewProjectMode {
    #[default]
    Group,
    Solo,
}

/// `NewProjectDialog` state: step 1 is the folder + name, step 2 is the
/// task + group/solo choice. Nothing is created until step 2, so Back never
/// leaves a stray workspace behind.
pub struct NewProjectDialog {
    pub open: bool,
    /// 1 = folder/name, 2 = task/mode.
    pub step: u8,
    pub mode: NewProjectMode,
    pub name: rune::TextEdit,
    pub path: rune::TextEdit,
    pub task: rune::TextEdit,
    pub team: std::collections::BTreeMap<String, u32>,
    pub planner: String,
    pub start_mode: String,
    pub start_date: rune::TextEdit,
    pub start_time: rune::TextEdit,
    pub repeat: String,
    pub repeat_active: bool,
    pub review_plan: bool,
    pub auto_plan: bool,
    pub max_parallel: u32,
    pub advanced: bool,
    pub busy: bool,
    pub error: Option<String>,
    pub inbox: Option<std::sync::mpsc::Receiver<Result<NewProjectCreated, String>>>,
    /// Paint-only hover tracks for the dialog's borders and text colours.
    pub hover: crate::motion::HoverSet,
}

impl Default for NewProjectDialog {
    fn default() -> Self {
        Self {
            open: false,
            step: 1,
            mode: NewProjectMode::Group,
            name: rune::TextEdit::new(""),
            path: rune::TextEdit::new(""),
            task: rune::TextEdit::new(""),
            team: [("developer".to_string(), 1u32)].into_iter().collect(),
            planner: "orchestrator".to_string(),
            start_mode: "now".to_string(),
            start_date: rune::TextEdit::new(""),
            start_time: rune::TextEdit::new("09:00"),
            repeat: "none".to_string(),
            repeat_active: false,
            review_plan: true,
            auto_plan: true,
            max_parallel: 1,
            advanced: false,
            busy: false,
            error: None,
            inbox: None,
            hover: crate::motion::HoverSet::default(),
        }
    }
}

impl Clone for NewProjectDialog {
    fn clone(&self) -> Self {
        Self {
            open: self.open,
            step: self.step,
            mode: self.mode,
            name: self.name.clone(),
            path: self.path.clone(),
            task: self.task.clone(),
            team: self.team.clone(),
            planner: self.planner.clone(),
            start_mode: self.start_mode.clone(),
            start_date: self.start_date.clone(),
            start_time: self.start_time.clone(),
            repeat: self.repeat.clone(),
            repeat_active: self.repeat_active,
            review_plan: self.review_plan,
            auto_plan: self.auto_plan,
            max_parallel: self.max_parallel,
            advanced: self.advanced,
            busy: self.busy,
            error: self.error.clone(),
            inbox: None,
            hover: self.hover.clone(),
        }
    }
}

/// What step 2 created: the workspace + its first chat, plus the group
/// project when the team mode was chosen. The shell opens the chat and the
/// project modal after the worker sends this.
#[derive(Debug, Clone, PartialEq)]
pub struct NewProjectCreated {
    pub workspace: crate::chats::ChatWorkspace,
    pub chat_id: String,
    pub chat_title: String,
    pub project_id: Option<String>,
    /// Solo mode seeds this prompt into the new chat's dock.
    pub prompt: String,
}

pub struct ProjectsState {
    pub host: String,
    pub port: u16,
    /// Server-side scope (`fetchGroupProjects(workspaceId)`); empty = global.
    /// Chats are the only type now, so this stays empty (global) — the field
    /// remains because the server still scopes when a caller sets it.
    pub workspace_id: String,
    /// Last `scoped` flag the server reported (drives the rail badge).
    pub scoped: bool,
    pub projects: Vec<GroupProject>,
    pub loading: bool,
    pub error: Option<String>,
    pub last_ok: f64,
    pub auto: bool,
    pub inbox: Option<std::sync::mpsc::Receiver<Result<ProjectsSnapshot, String>>>,
    /// `NewProjectDialog`: the full two-step folder/name → task/mode flow.
    pub dialog: NewProjectDialog,
    /// Creation finished; the shell takes it once and opens the chat/project.
    pub created: Option<NewProjectCreated>,
    /// Detail modal/chat/rail state (`GroupProjectModal`).
    pub group: crate::group::GroupState,
    /// Sidebar management: open kebab for this project id.
    pub menu: Option<String>,
    /// First press arms Trash; second press moves it.
    pub confirm_delete: Option<String>,
    pub action_busy: Option<String>,
    pub action_inbox: Option<std::sync::mpsc::Receiver<Result<String, String>>>,
    pub trash: Vec<TrashProject>,
    /// Trash sheet open (`projects-trash-*` overlay).
    pub show_trash: bool,
    /// One initial `/api/groups/trash` load per session, so the footer count is real.
    pub trash_loaded: bool,
    pub trash_inbox: Option<std::sync::mpsc::Receiver<Result<Vec<TrashProject>, String>>>,
    pub agents: Vec<ProjectAgentOption>,
    pub agents_loaded: bool,
    pub agents_inbox: Option<std::sync::mpsc::Receiver<Result<Vec<ProjectAgentOption>, String>>>,
}

impl std::fmt::Debug for ProjectsState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectsState")
            .field("projects", &self.projects.len())
            .field("loading", &self.loading)
            .field("error", &self.error)
            .finish()
    }
}

impl Clone for ProjectsState {
    fn clone(&self) -> Self {
        Self {
            host: self.host.clone(),
            port: self.port,
            workspace_id: self.workspace_id.clone(),
            scoped: self.scoped,
            projects: self.projects.clone(),
            loading: self.loading,
            error: self.error.clone(),
            last_ok: self.last_ok,
            auto: self.auto,
            inbox: None,
            dialog: self.dialog.clone(),
            created: self.created.clone(),
            group: self.group.clone(),
            menu: self.menu.clone(),
            confirm_delete: self.confirm_delete.clone(),
            action_busy: self.action_busy.clone(),
            action_inbox: None,
            trash: self.trash.clone(),
            show_trash: self.show_trash,
            trash_loaded: self.trash_loaded,
            trash_inbox: None,
            agents: self.agents.clone(),
            agents_loaded: self.agents_loaded,
            agents_inbox: None,
        }
    }
}

impl Default for ProjectsState {
    fn default() -> Self {
        Self {
            host: crate::rune_transcript::api_host(),
            port: crate::rune_transcript::api_port(),
            workspace_id: String::new(),
            scoped: false,
            projects: Vec::new(),
            loading: false,
            error: None,
            last_ok: 0.0,
            auto: true,
            inbox: None,
            dialog: NewProjectDialog::default(),
            created: None,
            group: crate::group::GroupState::default(),
            menu: None,
            confirm_delete: None,
            action_busy: None,
            action_inbox: None,
            trash: Vec::new(),
            show_trash: false,
            trash_loaded: false,
            trash_inbox: None,
            agents: Vec::new(),
            agents_loaded: false,
            agents_inbox: None,
        }
    }
}

/// Host access for the board.
pub trait ProjectsHost {
    fn projects_mut(&mut self) -> &mut ProjectsState;
}

/// Spawn a worker refresh. No-op while one is in flight.
pub fn refresh_projects(s: &mut ProjectsState) {
    if s.loading {
        return;
    }
    s.loading = true;
    s.error = None;
    let (tx, rx) = std::sync::mpsc::channel();
    s.inbox = Some(rx);
    let ws = s.workspace_id.clone();
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let path = if ws.trim().is_empty() {
            "/api/groups".to_string()
        } else {
            format!("/api/groups?workspace_id={}", ws.trim())
        };
        let result = match crate::transport::fetch_json(&path).await {
            Ok(v) => Ok(ProjectsSnapshot::from_json(&v)),
            Err(e) => Err(e),
        };
        let _ = tx.send(result);
    });
    #[cfg(not(target_arch = "wasm32"))]
    {
        let (host, port) = (s.host.clone(), s.port);
        std::thread::spawn(move || {
            let _ = tx.send(ProjectsSnapshot::fetch(&host, port, &ws));
        });
    }
}

/// Load the visible agents for the create form and settings pickers.
pub fn load_project_agents(s: &mut ProjectsState) {
    if s.agents_loaded || s.agents_inbox.is_some() {
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    s.agents_inbox = Some(rx);
    #[cfg(not(target_arch = "wasm32"))]
    let (host, port) = (s.host.clone(), s.port);
    #[cfg(target_arch = "wasm32")]
    {
        wasm_bindgen_futures::spawn_local(async move {
            let result = match crate::transport::fetch_json("/api/config/agents").await {
                Ok(value) => Ok(parse_agent_options(&value)),
                Err(error) => Err(error),
            };
            let _ = tx.send(result);
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let result = crate::transport::get_json(&host, port, "/api/config/agents")
            .map(|value| parse_agent_options(&value));
        let _ = tx.send(result);
    });
}

fn parse_agent_options(value: &serde_json::Value) -> Vec<ProjectAgentOption> {
    value
        .get("agents")
        .and_then(|x| x.as_array())
        .map(|agents| {
            agents
                .iter()
                .map(ProjectAgentOption::from_json)
                .filter(|agent| !agent.key.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

pub fn refresh_trash(s: &mut ProjectsState) {
    if s.trash_inbox.is_some() {
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    s.trash_inbox = Some(rx);
    #[cfg(not(target_arch = "wasm32"))]
    let (host, port) = (s.host.clone(), s.port);
    #[cfg(target_arch = "wasm32")]
    {
        wasm_bindgen_futures::spawn_local(async move {
            let result = match crate::transport::fetch_json("/api/groups/trash").await {
                Ok(value) => Ok(parse_trash(&value)),
                Err(error) => Err(error),
            };
            let _ = tx.send(result);
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let result = crate::transport::get_json(&host, port, "/api/groups/trash")
            .map(|value| parse_trash(&value));
        let _ = tx.send(result);
    });
}

fn parse_trash(value: &serde_json::Value) -> Vec<TrashProject> {
    value
        .get("projects")
        .and_then(|x| x.as_array())
        .map(|projects| projects.iter().map(TrashProject::from_json).collect())
        .unwrap_or_default()
}

/// Open the Trash sheet and refresh its list. Used by the pinned sidebar
/// footer; the sheet stays open while items are restored or deleted.
pub fn open_trash(s: &mut ProjectsState) {
    s.show_trash = true;
    s.error = None;
    refresh_trash(s);
}

pub fn close_trash(s: &mut ProjectsState) {
    s.show_trash = false;
}

/// Start/pause/stop/trash one project without opening its modal.
pub fn project_action(s: &mut ProjectsState, id: &str, action: &str) {
    if s.action_busy.is_some() {
        return;
    }
    let id = id.to_string();
    let action = action.to_string();
    s.action_busy = Some(format!("{action}:{id}"));
    s.menu = None;
    s.confirm_delete = None;
    s.error = None;
    let (tx, rx) = std::sync::mpsc::channel();
    s.action_inbox = Some(rx);
    #[cfg(not(target_arch = "wasm32"))]
    let (host, port) = (s.host.clone(), s.port);
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let path = if action == "trash" {
            format!("/api/groups/{id}")
        } else {
            format!("/api/groups/{id}/{action}")
        };
        let method = if action == "trash" { "DELETE" } else { "POST" };
        let result =
            crate::transport::send_json(&host, port, method, &path, &serde_json::json!({})).map(
                |_| match action.as_str() {
                    "trash" => "Moved to Trash.".to_string(),
                    "start" => "Project started.".to_string(),
                    "pause" => "Project paused.".to_string(),
                    "stop" => "Project stopped.".to_string(),
                    "close" => "Project closed.".to_string(),
                    "restart" => "New cycle started.".to_string(),
                    _ => "Project updated.".to_string(),
                },
            );
        let _ = tx.send(result);
    });
    #[cfg(target_arch = "wasm32")]
    {
        wasm_bindgen_futures::spawn_local(async move {
            let path = if action == "trash" {
                format!("/api/groups/{id}")
            } else {
                format!("/api/groups/{id}/{action}")
            };
            let method = if action == "trash" { "DELETE" } else { "POST" };
            let result =
                match crate::transport::fetch_send(method, &path, Some(&serde_json::json!({})))
                    .await
                {
                    Ok(_) => Ok(match action.as_str() {
                        "trash" => "Moved to Trash.".to_string(),
                        "start" => "Project started.".to_string(),
                        "pause" => "Project paused.".to_string(),
                        "stop" => "Project stopped.".to_string(),
                        "close" => "Project closed.".to_string(),
                        _ => "Project updated.".to_string(),
                    }),
                    Err(error) => Err(error),
                };
            let _ = tx.send(result);
        });
    }
}

pub fn restore_trash(s: &mut ProjectsState, folder: &str) {
    if s.action_busy.is_some() {
        return;
    }
    let folder = folder.to_string();
    s.action_busy = Some(format!("restore:{folder}"));
    let (tx, rx) = std::sync::mpsc::channel();
    s.action_inbox = Some(rx);
    #[cfg(not(target_arch = "wasm32"))]
    let (host, port) = (s.host.clone(), s.port);
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let result = crate::transport::send_json(
            &host,
            port,
            "POST",
            &format!("/api/groups/trash/{folder}/restore"),
            &serde_json::json!({}),
        )
        .map(|_| "Project restored.".to_string());
        let _ = tx.send(result);
    });
    #[cfg(target_arch = "wasm32")]
    {
        wasm_bindgen_futures::spawn_local(async move {
            let result = crate::transport::fetch_send(
                "POST",
                &format!("/api/groups/trash/{folder}/restore"),
                Some(&serde_json::json!({})),
            )
            .await
            .map(|_| "Project restored.".to_string());
            let _ = tx.send(result);
        });
    }
}

pub fn delete_trash(s: &mut ProjectsState, folder: &str) {
    if s.action_busy.is_some() {
        return;
    }
    let folder = folder.to_string();
    s.action_busy = Some(format!("delete:{folder}"));
    let (tx, rx) = std::sync::mpsc::channel();
    s.action_inbox = Some(rx);
    #[cfg(not(target_arch = "wasm32"))]
    let (host, port) = (s.host.clone(), s.port);
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let result = crate::transport::send_json(
            &host,
            port,
            "DELETE",
            &format!("/api/groups/trash/{folder}"),
            &serde_json::json!({}),
        )
        .map(|_| "Deleted forever.".to_string());
        let _ = tx.send(result);
    });
    #[cfg(target_arch = "wasm32")]
    {
        wasm_bindgen_futures::spawn_local(async move {
            let result = crate::transport::fetch_send(
                "DELETE",
                &format!("/api/groups/trash/{folder}"),
                None,
            )
            .await
            .map(|_| "Deleted forever.".to_string());
            let _ = tx.send(result);
        });
    }
}

pub fn open_project_edit(s: &mut ProjectsState, id: &str) {
    let (host, port) = (s.host.clone(), s.port);
    s.group.open_with_settings(host, port, id.to_string());
}

/// Drain the inbox and auto-refresh at most every 15s (the supervisor ticks
/// every 15s; polling faster is waste — `useGroupProjects` POLL_MS). Shared
/// by every host so the board, the rail and the shell drain identically.
pub fn poll_projects_state(s: &mut ProjectsState, clock: f64) -> bool {
    let (msgs, _) = crate::rooms::drain_results(&mut s.inbox);
    let mut changed = false;
    for msg in msgs {
        match msg {
            Ok(snap) => {
                s.projects = snap.projects;
                s.scoped = snap.scoped;
                s.error = None;
                s.last_ok = clock;
            }
            Err(message) => {
                s.error = Some(message);
            }
        }
        s.loading = false;
        changed = true;
    }
    let (created, dead) = crate::rooms::drain_results(&mut s.dialog.inbox);
    for result in created {
        s.dialog.busy = false;
        match result {
            Ok(done) => {
                s.dialog.open = false;
                s.dialog.error = None;
                s.created = Some(done);
            }
            Err(message) => {
                s.dialog.error = Some(message);
            }
        }
        changed = true;
    }
    if dead && s.dialog.busy {
        // The worker dropped without an answer: never leave the modal stuck.
        s.dialog.busy = false;
        if s.dialog.error.is_none() {
            s.dialog.error = Some("Could not create the project.".to_string());
        }
        changed = true;
    }
    let (agents, dead_agents) = crate::rooms::drain_results(&mut s.agents_inbox);
    for result in agents {
        s.agents_loaded = true;
        match result {
            Ok(agents) => s.agents = agents,
            Err(error) => s.error = Some(error),
        }
        changed = true;
    }
    if dead_agents && !s.agents_loaded {
        s.agents_loaded = true;
        changed = true;
    }
    let (actions, _) = crate::rooms::drain_results(&mut s.action_inbox);
    for result in actions {
        s.action_busy = None;
        match result {
            Ok(_) => {
                refresh_projects(s);
                refresh_trash(s);
            }
            Err(error) => s.error = Some(error),
        }
        changed = true;
    }
    let (trash, dead_trash) = crate::rooms::drain_results(&mut s.trash_inbox);
    for result in trash {
        s.trash_loaded = true;
        match result {
            Ok(projects) => s.trash = projects,
            Err(error) => s.error = Some(error),
        }
        changed = true;
    }
    if dead_trash {
        s.trash_loaded = true;
        changed = true;
    }
    if s.auto && !s.loading && clock - s.last_ok > 15.0 {
        refresh_projects(s);
        changed = true;
    }
    changed
}

/// Take the workspace + chat + project a finished dialog created. The shell
/// opens them once, so polling can never reopen a chat the user closed.
pub fn take_new_project(s: &mut ProjectsState) -> Option<NewProjectCreated> {
    s.created.take()
}

fn reset_focus(d: &mut NewProjectDialog) {
    d.name.focused = false;
    d.path.focused = false;
    d.task.focused = false;
}

/// Open `NewProjectDialog` on step 1, as a fresh mount: the reference UI's dialog owns
/// its name/path/task state, so reopening starts empty.
pub fn open_new_project(s: &mut ProjectsState) {
    load_project_agents(s);
    let d = &mut s.dialog;
    if d.busy {
        return;
    }
    d.open = true;
    d.step = 1;
    d.mode = NewProjectMode::Group;
    d.error = None;
    // Fresh mount: no stale hover track from the previous open.
    d.hover.retain(|_| false);
    d.name.text.clear();
    d.path.text.clear();
    d.task.text.clear();
    d.team = [("developer".to_string(), 1u32)].into_iter().collect();
    d.planner = "orchestrator".to_string();
    d.start_mode = "now".to_string();
    d.repeat = "none".to_string();
    d.repeat_active = false;
    d.review_plan = true;
    d.auto_plan = true;
    d.max_parallel = 1;
    d.advanced = false;
    if let Some(local) = chrono::Local::now().date_naive().and_hms_opt(9, 0, 0) {
        d.start_date.text = local.format("%Y-%m-%d").to_string();
    }
    d.start_time.text = "09:00".to_string();
    d.name.anchor = 0;
    d.name.focus = 0;
    d.path.anchor = 0;
    d.path.focus = 0;
    d.task.anchor = 0;
    d.task.focus = 0;
    reset_focus(d);
    d.name.focused = true;
}

/// Close the dialog; busy creations keep it up (the reference UI disables close/cancel
/// until the create settles).
pub fn close_new_project(s: &mut ProjectsState) {
    let d = &mut s.dialog;
    if d.busy {
        return;
    }
    d.open = false;
    reset_focus(d);
}

/// Step 1 → 2. Enter in the name or path input calls this; an empty path
/// keeps step 1 and reports the same message as the reference UI.
pub fn new_project_next(s: &mut ProjectsState) {
    let d = &mut s.dialog;
    if d.busy || !d.open {
        return;
    }
    if d.path.text.trim().is_empty() {
        // The reference UI keeps the current focus and only shows the note.
        d.error = Some("Choose a folder first.".to_string());
        return;
    }
    d.error = None;
    d.step = 2;
    reset_focus(d);
    d.task.focused = true;
}

/// Group/solo radiogroup selection; clears the validation note like the reference UI.
pub fn new_project_mode(s: &mut ProjectsState, mode: NewProjectMode) {
    let d = &mut s.dialog;
    if d.busy {
        return;
    }
    d.mode = mode;
    d.error = None;
}

/// Step 2 → 1 without creating anything.
pub fn new_project_back(s: &mut ProjectsState) {
    let d = &mut s.dialog;
    if d.busy || !d.open {
        return;
    }
    d.step = 1;
    d.error = None;
    // The reference UI remounts step 1 without autofocus; the Back button simply goes.
    reset_focus(d);
}

fn json_id(v: &serde_json::Value) -> Option<String> {
    for key in ["id", "chat", "project"] {
        if let Some(id) = v
            .get(key)
            .and_then(|x| if key == "id" { Some(x) } else { x.get("id") })
            .and_then(|x| x.as_str())
            .filter(|id| !id.is_empty())
        {
            return Some(id.to_string());
        }
    }
    None
}

fn workspace_from_json(
    v: &serde_json::Value,
    path: &str,
    requested_name: &str,
) -> Result<crate::chats::ChatWorkspace, String> {
    let id = json_id(v)
        .ok_or_else(|| "Could not create the project — check the folder path.".to_string())?;
    let fallback_name = std::path::Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Project")
        .to_string();
    let name = v
        .get("name")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if requested_name.is_empty() {
                fallback_name
            } else {
                requested_name.to_string()
            }
        });
    Ok(crate::chats::ChatWorkspace {
        id,
        name,
        kind: v
            .get("workspaceKind")
            .or_else(|| v.get("kind"))
            .and_then(|x| x.as_str())
            .unwrap_or("project")
            .to_string(),
        path: v
            .get("path")
            .and_then(|x| x.as_str())
            .unwrap_or(path)
            .to_string(),
        chat_count: v.get("chatCount").and_then(|x| x.as_i64()).unwrap_or(0),
        exists: v.get("exists").and_then(|x| x.as_bool()).unwrap_or(true),
    })
}

#[derive(Debug, Clone)]
struct ProjectSetup {
    team: std::collections::BTreeMap<String, u32>,
    planner: String,
    start_mode: String,
    start_at: Option<f64>,
    recurrence: String,
    repeat_active: bool,
    review_plan: bool,
    auto_plan: bool,
    max_parallel: u32,
}

fn dialog_start_at(d: &NewProjectDialog) -> Result<Option<f64>, String> {
    if d.start_mode != "scheduled" {
        return Ok(None);
    }
    let date = d.start_date.text.trim();
    if date.is_empty() {
        return Err("Choose a start date.".to_string());
    }
    let combined = format!("{date} {}", d.start_time.text.trim());
    let parsed = chrono::NaiveDateTime::parse_from_str(&combined, "%Y-%m-%d %H:%M")
        .map_err(|_| "Use date YYYY-MM-DD and time HH:MM.".to_string())?;
    let local = chrono::Local
        .from_local_datetime(&parsed)
        .single()
        .ok_or_else(|| "That local start time is invalid.".to_string())?;
    Ok(Some(local.timestamp() as f64))
}

/// `POST /api/workspaces` → `POST /api/workspaces/{id}/chats` → optional
/// `POST /api/groups`, the exact sequence behind the reference UI's two-step dialog.
/// Nothing is created before this point, so Back has no side effects.
pub fn create_new_project(s: &mut ProjectsState) {
    let d = &mut s.dialog;
    if d.busy || !d.open {
        return;
    }
    let path = d.path.text.trim().to_string();
    let name = d.name.text.trim().to_string();
    let task = d.task.text.trim().to_string();
    if path.is_empty() {
        d.step = 1;
        d.error = Some("Choose a folder first.".to_string());
        return;
    }
    if d.mode == NewProjectMode::Group && task.is_empty() {
        d.error = Some("Tell the team what to build.".to_string());
        return;
    }
    if d.mode == NewProjectMode::Group && d.team.values().copied().sum::<u32>() == 0 {
        d.error = Some("Add at least one agent.".to_string());
        return;
    }
    let start_at = match dialog_start_at(d) {
        Ok(value) => value,
        Err(error) => {
            d.error = Some(error);
            return;
        }
    };
    d.busy = true;
    d.error = None;
    let setup = ProjectSetup {
        team: d.team.clone(),
        planner: d.planner.clone(),
        start_mode: d.start_mode.clone(),
        start_at,
        recurrence: d.repeat.clone(),
        repeat_active: d.repeat_active,
        review_plan: d.review_plan,
        auto_plan: d.auto_plan,
        max_parallel: d.max_parallel.clamp(1, 8),
    };
    let (tx, rx) = std::sync::mpsc::channel();
    d.inbox = Some(rx);
    #[cfg(not(target_arch = "wasm32"))]
    let (host, port) = (s.host.clone(), s.port);
    let mode = d.mode;
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let _ = tx.send(complete_new_project(
            &host, port, &name, &path, &task, mode, setup,
        ));
    });
    #[cfg(target_arch = "wasm32")]
    {
        wasm_bindgen_futures::spawn_local(async move {
            let _ = tx.send(complete_new_project_wasm(name, path, task, mode, setup).await);
        });
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn complete_new_project(
    host: &str,
    port: u16,
    name: &str,
    path: &str,
    task: &str,
    mode: NewProjectMode,
    setup: ProjectSetup,
) -> Result<NewProjectCreated, String> {
    let workspace = crate::transport::send_json(
        host,
        port,
        "POST",
        "/api/workspaces",
        &serde_json::json!({ "path": path, "name": name }),
    )
    .map_err(|_| "Could not create the project — check the folder path.".to_string())
    .and_then(|v| workspace_from_json(&v, path, name))?;
    let (chat_id, chat_title) = if mode == NewProjectMode::Solo {
        let chat = crate::transport::send_json(
            host,
            port,
            "POST",
            &format!("/api/workspaces/{}/chats", workspace.id),
            &serde_json::json!({ "title": "New Chat", "model": "Automatic Fallback" }),
        )
        .map_err(|_| "Could not create the project — check the folder path.".to_string())?;
        (
            json_id(&chat).ok_or_else(|| {
                "Could not create the project — check the folder path.".to_string()
            })?,
            chat.get("title")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("New Chat")
                .to_string(),
        )
    } else {
        (String::new(), String::new())
    };
    let project_id = if mode == NewProjectMode::Group {
        let members: Vec<serde_json::Value> = setup
            .team
            .iter()
            .filter(|(_, amount)| **amount > 0)
            .map(|(key, amount)| serde_json::json!({"agent_key": key, "amount": amount}))
            .collect();
        let payload = serde_json::json!({
            "title": if name.is_empty() { "Project" } else { name },
            "goal": task,
            "workspace_id": workspace.id,
            "workspace_path": workspace.path,
            "members": members,
            "start_mode": setup.start_mode,
            "start_at": setup.start_at,
            "recurrence": setup.recurrence,
            "repeat_active": setup.repeat_active,
            "plan_review": setup.review_plan,
            "auto_plan": setup.auto_plan,
            "planner_agent": setup.planner,
            "max_parallel": setup.max_parallel,
        });
        let project = crate::transport::send_json(host, port, "POST", "/api/groups", &payload)
            .map_err(|error| format!("Could not create the group project: {error}"))?;
        Some(
            json_id(&project)
                .ok_or_else(|| "The backend did not return a project id.".to_string())?,
        )
    } else {
        None
    };
    Ok(NewProjectCreated {
        workspace,
        chat_id,
        chat_title,
        project_id,
        prompt: if mode == NewProjectMode::Solo {
            task.to_string()
        } else {
            String::new()
        },
    })
}

#[cfg(target_arch = "wasm32")]
async fn complete_new_project_wasm(
    name: String,
    path: String,
    task: String,
    mode: NewProjectMode,
    setup: ProjectSetup,
) -> Result<NewProjectCreated, String> {
    let workspace = crate::transport::fetch_send(
        "POST",
        "/api/workspaces",
        Some(&serde_json::json!({ "path": &path, "name": &name })),
    )
    .await
    .map_err(|_| "Could not create the project — check the folder path.".to_string())
    .and_then(|v| workspace_from_json(&v, &path, &name))?;
    let (chat_id, chat_title) = if mode == NewProjectMode::Solo {
        let chat = crate::transport::fetch_send(
            "POST",
            &format!("/api/workspaces/{}/chats", workspace.id),
            Some(&serde_json::json!({ "title": "New Chat", "model": "Automatic Fallback" })),
        )
        .await
        .map_err(|_| "Could not create the project — check the folder path.".to_string())?;
        (
            json_id(&chat).ok_or_else(|| {
                "Could not create the project — check the folder path.".to_string()
            })?,
            chat.get("title")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("New Chat")
                .to_string(),
        )
    } else {
        (String::new(), String::new())
    };
    let project_id = if mode == NewProjectMode::Group {
        let members: Vec<serde_json::Value> = setup
            .team
            .iter()
            .filter(|(_, amount)| **amount > 0)
            .map(|(key, amount)| serde_json::json!({"agent_key": key, "amount": amount}))
            .collect();
        let payload = serde_json::json!({
            "title": if name.is_empty() { "Project" } else { &name },
            "goal": &task,
            "workspace_id": &workspace.id,
            "workspace_path": &workspace.path,
            "members": members,
            "start_mode": setup.start_mode,
            "start_at": setup.start_at,
            "recurrence": setup.recurrence,
            "repeat_active": setup.repeat_active,
            "plan_review": setup.review_plan,
            "auto_plan": setup.auto_plan,
            "planner_agent": setup.planner,
            "max_parallel": setup.max_parallel,
        });
        let project = crate::transport::fetch_send("POST", "/api/groups", Some(&payload))
            .await
            .map_err(|error| format!("Could not create the group project: {error}"))?;
        Some(
            json_id(&project)
                .ok_or_else(|| "The backend did not return a project id.".to_string())?,
        )
    } else {
        None
    };
    Ok(NewProjectCreated {
        workspace,
        chat_id,
        chat_title,
        project_id,
        prompt: if mode == NewProjectMode::Solo {
            task
        } else {
            String::new()
        },
    })
}

/// Projects sidebar section: the Group panel's project list.
///
/// Scoped by `ProjectsState.workspace_id` (empty = global); the `scoped`
/// badge shows what the server applied. Cards keep their live keys so the
/// shell tests and hit targets stay stable.
pub fn projects_section<S: ProjectsHost + 'static>(s: &ProjectsState) -> El {
    let count = s.projects.len();
    let refresh_glyph = crate::icons::lucide(
        &["M21 12a9 9 0 1 1-2.64-6.36", "M21 3v6h-6"],
        13.0,
        2.0,
        ink(if s.loading { "#52525b" } else { "#a1a1aa" }),
    );
    let mut refresh_icon = rune::el()
        .key("side-projects-refresh-icon")
        .size(13.0, 13.0)
        .inert()
        .shape(refresh_glyph);
    if s.loading {
        // One quiet turn per second, like the dialog's create loader.
        refresh_icon = refresh_icon.looping(rune::LoopSpec::rotation(1.0));
    }
    let scope_label = if s.scoped { "Scoped" } else { "All" };
    let scope_help = if s.scoped {
        "Scoped to this workspace"
    } else {
        "Showing all projects"
    };
    let header = row()
        .key("side-projects-head")
        .w_full()
        .items_center()
        .gap(6.0)
        .child(
            rune::el()
                .key("side-projects-icon")
                .size(24.0, 24.0)
                .radius(7.0)
                .border(1.0, ink("#ffffff10"))
                .border_layout()
                .fill(ink("#ffffff08"))
                .center()
                .inert()
                .child(
                    rune::el()
                        .size(12.0, 12.0)
                        .inert()
                        .shape(crate::icons::folder_kanban(12.0, ink("#a1a1aa"))),
                ),
        )
        .child(
            text("Projects".to_string())
                .key("side-projects-title")
                .font(rune::tok::TextStyle::new(12.5, 650.0))
                .color(ink("#f4f4f5")),
        )
        .child(
            text(count.to_string())
                .key("side-projects-count")
                .font(rune::tok::TextStyle::new(9.0, 650.0))
                .px(5.0)
                .py(1.0)
                .radius(5.0)
                .fill(ink("#ffffff0d"))
                .color(ink("#a1a1aa")),
        )
        .child(rune::el().grow(1.0))
        .child(
            row()
                .key("side-projects-scope")
                .items_center()
                .gap(3.0)
                .px(6.0)
                .py(2.0)
                .radius(5.0)
                .fill(ink("#ffffff06"))
                .border(1.0, ink("#ffffff10"))
                .border_layout()
                .help(scope_help)
                .child(
                    rune::el()
                        .size(9.0, 9.0)
                        .inert()
                        .shape(crate::icons::globe(9.0, ink("#71717a"))),
                )
                .child(
                    text(scope_label.to_string())
                        .font(rune::tok::TextStyle::new(8.5, 600.0))
                        .color(ink("#71717a")),
                ),
        )
        .child(
            rune::el()
                .key("side-projects-refresh")
                .role("button")
                .focusable(true)
                .label("Refresh projects")
                .help("Refresh projects")
                .size(24.0, 24.0)
                .radius(6.0)
                .center()
                .hover(ink("#ffffff10"))
                .on_press_enter(|s: &mut S| {
                    refresh_projects(s.projects_mut());
                })
                .child(refresh_icon),
        );

    let new_button = row()
        .key("side-projects-new")
        .w_full()
        .items_center()
        .justify_center()
        .gap(7.0)
        .py(9.0)
        .radius(9.0)
        .fill(ink("#ffffff0d"))
        .border(1.0, ink("#ffffff1f"))
        .border_layout()
        .role("button")
        .focusable(true)
        .label("New project")
        .help("New group project")
        .hover(ink("#ffffff16"))
        .on_press_enter(|s: &mut S| open_new_project(s.projects_mut()))
        .child(
            rune::el()
                .size(12.0, 12.0)
                .inert()
                .shape(crate::icons::plus(12.0, ink("#e4e4e7"))),
        )
        .child(
            text("New project".to_string())
                .font(rune::tok::TextStyle::new(11.0, 600.0))
                .color(ink("#e4e4e7")),
        );

    let mut list = col()
        .key("side-projects-list")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(10.0)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .scroll_fade(rune::ScrollFade::strength(14.0));

    if s.projects.is_empty() && !s.loading {
        list = list.child(
            col()
                .key("side-projects-empty")
                .w_full()
                .items_center()
                .gap(7.0)
                .py(22.0)
                .child(
                    rune::el()
                        .key("side-projects-empty-icon")
                        .size(36.0, 36.0)
                        .radius(10.0)
                        .border(1.0, ink("#ffffff0f"))
                        .border_layout()
                        .fill(ink("#ffffff06"))
                        .center()
                        .inert()
                        .child(
                            rune::el()
                                .size(17.0, 17.0)
                                .inert()
                                .shape(crate::icons::folder_kanban(17.0, ink("#52525b"))),
                        ),
                )
                .child(
                    text("No projects yet".to_string())
                        .font(rune::tok::TextStyle::new(11.0, 600.0))
                        .color(ink("#a1a1aa")),
                )
                .child(
                    text("Create one to hand a goal to a team.".to_string())
                        .w_full()
                        .align(rune::Align::Center)
                        .font(rune::tok::TextStyle::new(9.5, 400.0))
                        .color(ink("#52525b")),
                ),
        );
    } else if !s.projects.is_empty() {
        list = list.child(
            text("ACTIVE".to_string())
                .font(rune::tok::TextStyle::new(8.5, 700.0))
                .color(ink("#52525b")),
        );
    }

    // Waiting projects first, otherwise server order (stable sort).
    let mut ordered: Vec<&GroupProject> = s.projects.iter().collect();
    ordered.sort_by_key(|p| std::cmp::Reverse(p.waiting));
    for p in ordered {
        list = list.child(project_card::<S>("side-projects", p, true, s));
    }
    if p_waiting_note(s) {
        list = list.child(
            text("Waiting on your approval".to_string())
                .key("side-projects-waiting")
                .font(rune::tok::TextStyle::new(9.5, 500.0))
                .color(ink("#a1a1aa")),
        );
    }
    if let Some(err) = &s.error {
        list = list.child(
            text(err.clone())
                .key("side-projects-error")
                .role("alert")
                .live_region(rune::LiveRegion::Assertive)
                .font(rune::tok::TextStyle::new(10.0, 400.0))
                .color(ink("#f87171")),
        );
    }

    // Pinned footer: the old inline Trash block and its sticky status line
    // are replaced by one compact action that opens the Trash sheet.
    col()
        .key("side-projects")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(8.0)
        .pb(12.0)
        .child(header)
        .child(new_button)
        .child(list)
        .child(
            row()
                .key("side-projects-trash-open")
                .w_full()
                .items_center()
                .gap(7.0)
                .px(8.0)
                .py(7.0)
                .radius(8.0)
                .fill(ink("#ffffff05"))
                .border(1.0, ink("#ffffff10"))
                .border_layout()
                .role("button")
                .focusable(true)
                .label("Open Trash")
                .help("Open Trash")
                .hover(ink("#ffffff0a"))
                .on_press_enter(|s: &mut S| open_trash(s.projects_mut()))
                .child(
                    rune::el()
                        .size(12.0, 12.0)
                        .inert()
                        .shape(crate::icons::trash(12.0, ink("#71717a"))),
                )
                .child(
                    text("Trash".to_string())
                        .grow(1.0)
                        .font(rune::tok::TextStyle::new(9.5, 600.0))
                        .color(ink("#a1a1aa")),
                )
                .child(
                    text(s.trash.len().to_string())
                        .font(rune::tok::TextStyle::new(8.5, 600.0))
                        .px(5.0)
                        .py(1.0)
                        .radius(4.0)
                        .fill(ink("#ffffff08"))
                        .color(ink(if s.trash.is_empty() {
                            "#52525b"
                        } else {
                            "#a1a1aa"
                        })),
                ),
        )
}

/// Trash sheet opened from the sidebar footer. Deleted projects keep their
/// restore/delete actions here instead of expanding inside the rail.
pub fn trash_sheet<S: ProjectsHost + 'static>(s: &ProjectsState, w: f32, h: f32) -> El {
    if !s.show_trash {
        return col().key("projects-trash-empty");
    }
    let panel_w = 460.0f32.min((w - 32.0).max(0.0));
    let max_card_h = (h - 32.0).max(260.0);
    let body_cap = (max_card_h - 66.0).max(120.0);
    let close = rune::el()
        .key("projects-trash-close")
        .size(24.0, 24.0)
        .radius(6.0)
        .center()
        .role("button")
        .focusable(true)
        .label("Close Trash")
        .hover(ink("#ffffff14"))
        .on_press_enter(|s: &mut S| close_trash(s.projects_mut()))
        .child(
            rune::el()
                .size(13.0, 13.0)
                .inert()
                .shape(crate::icons::x(13.0, ink("#71717a"))),
        );
    let head = row()
        .key("projects-trash-head")
        .w_full()
        .items_center()
        .gap(9.0)
        .px(16.0)
        .pt(14.0)
        .pb(10.0)
        .child(
            rune::el()
                .key("projects-trash-icon")
                .size(28.0, 28.0)
                .radius(8.0)
                .border(1.0, ink("#ffffff10"))
                .border_layout()
                .fill(ink("#ffffff08"))
                .center()
                .inert()
                .child(
                    rune::el()
                        .size(13.0, 13.0)
                        .inert()
                        .shape(crate::icons::trash(13.0, ink("#a1a1aa"))),
                ),
        )
        .child(
            col()
                .key("projects-trash-head-copy")
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(
                    row()
                        .key("projects-trash-title-row")
                        .items_center()
                        .gap(6.0)
                        .child(
                            text("Trash".to_string())
                                .key("projects-trash-title")
                                .font(rune::tok::TextStyle::new(14.0, 650.0))
                                .color(ink("#f4f4f5")),
                        )
                        .child(
                            text(s.trash.len().to_string())
                                .key("projects-trash-count")
                                .font(rune::tok::TextStyle::new(9.0, 650.0))
                                .px(5.0)
                                .py(1.0)
                                .radius(5.0)
                                .fill(ink("#ffffff0d"))
                                .color(ink("#a1a1aa")),
                        ),
                )
                .child(
                    text("Restore deleted projects or remove them forever.".to_string())
                        .font(rune::tok::TextStyle::new(9.5, 400.0))
                        .color(ink("#71717a")),
                ),
        )
        .child(close);

    let mut body = col()
        .key("projects-trash-body")
        .w_full()
        .min_h(0.0)
        .max_h(body_cap)
        .gap(8.0)
        .px(16.0)
        .pb(16.0)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .scroll_fade(rune::ScrollFade::strength(16.0));

    if !s.trash_loaded {
        body = body.child(
            row()
                .key("projects-trash-loading")
                .w_full()
                .items_center()
                .justify_center()
                .py(24.0)
                .child(
                    text("Loading Trash…".to_string())
                        .font(rune::tok::TextStyle::new(10.0, 400.0))
                        .color(ink("#52525b")),
                ),
        );
    } else if s.trash.is_empty() {
        body = body.child(
            col()
                .key("projects-trash-empty")
                .w_full()
                .items_center()
                .gap(6.0)
                .py(26.0)
                .child(
                    rune::el()
                        .size(38.0, 38.0)
                        .radius(11.0)
                        .border(1.0, ink("#ffffff0f"))
                        .border_layout()
                        .fill(ink("#ffffff06"))
                        .center()
                        .inert()
                        .child(
                            rune::el()
                                .size(18.0, 18.0)
                                .inert()
                                .shape(crate::icons::trash(18.0, ink("#3f3f46"))),
                        ),
                )
                .child(
                    text("Trash is empty".to_string())
                        .font(rune::tok::TextStyle::new(11.5, 600.0))
                        .color(ink("#a1a1aa")),
                )
                .child(
                    text("Projects you move to Trash appear here.".to_string())
                        .w_full()
                        .align(rune::Align::Center)
                        .font(rune::tok::TextStyle::new(9.5, 400.0))
                        .color(ink("#52525b")),
                ),
        );
    } else {
        for project in &s.trash {
            let stem = if project.folder.is_empty() {
                format!("projects-trash-item-{}", project.title)
            } else {
                format!("projects-trash-item-{}", project.folder)
            };
            let folder = project.folder.clone();
            let folder_delete = project.folder.clone();
            let busy = s.action_busy.is_some();
            let path = if project.workspace_path.is_empty() {
                project.folder.clone()
            } else {
                project.workspace_path.clone()
            };
            let mut restore = text("Restore".to_string())
                .key(format!("{stem}-restore"))
                .px(9.0)
                .py(4.0)
                .radius(6.0)
                .font(rune::tok::TextStyle::new(9.0, 600.0))
                .color(ink("#d4d4d8"))
                .fill(ink("#ffffff0a"))
                .border(1.0, ink("#ffffff14"))
                .border_layout()
                .role("button")
                .focusable(!busy)
                .label(format!("Restore {}", project.title));
            if !busy {
                restore = restore.on_press_enter(move |s: &mut S| {
                    restore_trash(s.projects_mut(), &folder);
                });
            }
            let mut delete = text("Delete forever".to_string())
                .key(format!("{stem}-delete"))
                .px(9.0)
                .py(4.0)
                .radius(6.0)
                .font(rune::tok::TextStyle::new(9.0, 600.0))
                .color(ink("#fda4af"))
                .fill(ink("#ffffff05"))
                .border(1.0, ink("#ffffff10"))
                .border_layout()
                .role("button")
                .focusable(!busy)
                .label(format!("Delete {} forever", project.title));
            if !busy {
                delete = delete.on_press_enter(move |s: &mut S| {
                    delete_trash(s.projects_mut(), &folder_delete);
                });
            }
            body = body.child(
                col()
                    .key(format!("{stem}-row"))
                    .w_full()
                    .gap(7.0)
                    .padding(10.0)
                    .radius(9.0)
                    .fill(ink("#ffffff05"))
                    .border(1.0, ink("#ffffff10"))
                    .border_layout()
                    .opacity(if busy { 0.6 } else { 1.0 })
                    .child(
                        col()
                            .w_full()
                            .min_w(0.0)
                            .gap(2.0)
                            .child(
                                text(project.title.clone())
                                    .truncate()
                                    .font(rune::tok::TextStyle::new(11.5, 600.0))
                                    .color(ink("#e4e4e7")),
                            )
                            .child(
                                text(path)
                                    .truncate()
                                    .font(rune::tok::TextStyle::new(9.0, 400.0).mono())
                                    .color(ink("#52525b")),
                            ),
                    )
                    .child(
                        row()
                            .w_full()
                            .items_center()
                            .gap(6.0)
                            .child(restore)
                            .child(delete)
                            .child(rune::el().grow(1.0)),
                    ),
            );
        }
    }
    if let Some(error) = &s.error {
        body = body.child(
            text(error.clone())
                .key("projects-trash-error")
                .role("alert")
                .live_region(rune::LiveRegion::Assertive)
                .w_full()
                .wrap()
                .font(rune::tok::TextStyle::new(10.0, 400.0))
                .color(ink("#f87171")),
        );
    }

    let card = col()
        .key("projects-trash-card")
        .w(panel_w)
        .max_h(max_card_h)
        .radius(16.0)
        .fill(ink("#141419f2"))
        .border(1.0, ink("#ffffff14"))
        .border_layout()
        .clip_rounded(16.0)
        .backdrop_blur(24.0)
        .box_shadow(rune::Shadow {
            x: 0.0,
            y: 25.0,
            blur: 50.0,
            spread: -12.0,
            color: rgba(0.0, 0.0, 0.0, 0.25),
            inset: false,
        })
        .transition(crate::motion::session_flow_enter())
        .hover_motion_within(crate::motion::HOVER, crate::motion::HOVER)
        .role("dialog")
        .label("Trash")
        .modal(true, |s: &mut S| close_trash(s.projects_mut()))
        .child(head)
        .child(body);

    rune::el()
        .key("projects-trash-backdrop")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(rgba(0.0, 0.0, 0.0, 0.60))
        .backdrop_blur(4.0)
        .center()
        .px(16.0)
        .py(16.0)
        .transition(crate::motion::backdrop_enter())
        .child(card)
}

fn dialog_style(size: f32, weight: f32) -> rune::tok::TextStyle {
    let mut style = rune::tok::TextStyle::new(size, weight);
    style.line_height = size * 1.5;
    style
}

fn dialog_snug(size: f32, weight: f32) -> rune::tok::TextStyle {
    let mut style = rune::tok::TextStyle::new(size, weight);
    style.line_height = size * 1.375;
    style
}

fn pick_project_folder<S: ProjectsHost + 'static>(_s: &mut S, tx: &mut rune::Tx) {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = tx;
        _s.projects_mut().dialog.error = Some(
            "Choosing a folder is available in the desktop app. Paste a path instead.".to_string(),
        );
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let options = rune::FileDialogOptions {
            title: "Choose a folder".to_string(),
            ..Default::default()
        };
        tx.open_folder(options, |s: &mut S, result, _tx| match result {
            Ok(Some(path)) => {
                let d = &mut s.projects_mut().dialog;
                d.path.text = path.to_string_lossy().into_owned();
                d.path.anchor = d.path.text.len();
                d.path.focus = d.path.text.len();
            }
            Ok(None) => {}
            Err(error) => s.projects_mut().dialog.error = Some(error.to_string()),
        });
    }
}

fn fallback_agents() -> Vec<ProjectAgentOption> {
    [
        (
            "developer",
            "Developer",
            "Software implementation and verification",
        ),
        (
            "general",
            "General",
            "Research, writing, admin, and signed-in tasks",
        ),
        ("ui", "UI", "Frontend design and browser verification"),
        ("devops", "DevOps", "Deployment, CI, and infrastructure"),
        ("explore", "Explore", "Read-only codebase mapping"),
        ("house", "House", "Smart-home control"),
        ("dfd", "DFD", "Agency clients and scaffolding"),
    ]
    .into_iter()
    .map(|(key, display, description)| ProjectAgentOption {
        key: key.to_string(),
        display: display.to_string(),
        description: description.to_string(),
        valid: true,
    })
    .collect()
}

fn team_picker<S: ProjectsHost + 'static>(s: &ProjectsState, d: &NewProjectDialog) -> El {
    let agents = if s.agents.is_empty() {
        fallback_agents()
    } else {
        s.agents.iter().filter(|a| a.valid).cloned().collect()
    };
    let total: u32 = d.team.values().copied().sum();
    let mut tiles: Vec<El> = Vec::new();
    for agent in agents {
        let amount = d.team.get(&agent.key).copied().unwrap_or(0);
        let add_key = agent.key.clone();
        let sub_key = agent.key.clone();
        let selected = amount > 0;
        tiles.push(
            row()
                .key(format!("new-project-agent-{}", agent.key))
                .grow(1.0)
                .min_w(0.0)
                .items_center()
                .gap(6.0)
                .padding(7.0)
                .radius(7.0)
                .fill(ink(if selected { "#ffffff0c" } else { "#ffffff04" }))
                .border(1.0, ink(if selected { "#ffffff20" } else { "#ffffff0c" }))
                .border_layout()
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            text(agent.display.clone())
                                .truncate()
                                .font(rune::tok::TextStyle::new(10.5, 600.0))
                                .color(ink("#e4e4e7")),
                        )
                        .child(
                            text(agent.description.clone())
                                .truncate()
                                .font(rune::tok::TextStyle::new(8.5, 400.0))
                                .color(ink("#71717a")),
                        ),
                )
                .child(
                    row()
                        .items_center()
                        .gap(2.0)
                        .child(
                            text("−".to_string())
                                .key(format!("new-project-agent-minus-{}", agent.key))
                                .size(20.0, 20.0)
                                .center()
                                .radius(5.0)
                                .fill(ink("#ffffff08"))
                                .font(rune::tok::TextStyle::new(11.0, 700.0))
                                .color(ink("#a1a1aa"))
                                .role("button")
                                .label(format!("Remove {}", agent.display))
                                .focusable(true)
                                .on_press_enter(move |s: &mut S| {
                                    let team = &mut s.projects_mut().dialog.team;
                                    let next =
                                        team.get(&sub_key).copied().unwrap_or(0).saturating_sub(1);
                                    if next == 0 {
                                        team.remove(&sub_key);
                                    } else {
                                        team.insert(sub_key.clone(), next);
                                    }
                                }),
                        )
                        .child(
                            text(amount.to_string())
                                .w(16.0)
                                .center()
                                .font(rune::tok::TextStyle::new(10.5, 700.0))
                                .color(ink(if selected { "#f4f4f5" } else { "#52525b" })),
                        )
                        .child(
                            text("+".to_string())
                                .key(format!("new-project-agent-plus-{}", agent.key))
                                .size(20.0, 20.0)
                                .center()
                                .radius(5.0)
                                .fill(ink("#ffffff12"))
                                .font(rune::tok::TextStyle::new(11.0, 700.0))
                                .color(ink("#e4e4e7"))
                                .role("button")
                                .label(format!("Add {}", agent.display))
                                .focusable(true)
                                .on_press_enter(move |s: &mut S| {
                                    let team = &mut s.projects_mut().dialog.team;
                                    let total: u32 = team.values().copied().sum();
                                    if total < 12 {
                                        let next = team.get(&add_key).copied().unwrap_or(0) + 1;
                                        team.insert(add_key.clone(), next.min(8));
                                    }
                                }),
                        ),
                ),
        );
    }

    // Two compact columns keep the whole roster visible without a nested
    // scroll area inside the dialog's own scroll viewport.
    let mut grid = col().w_full().gap(4.0);
    let mut tiles = tiles.into_iter();
    while let Some(first) = tiles.next() {
        let mut line = row().w_full().gap(4.0).items_stretch().child(first);
        line = match tiles.next() {
            Some(second) => line.child(second),
            None => line.child(rune::el().grow(1.0).min_w(0.0)),
        };
        grid = grid.child(line);
    }

    col()
        .w_full()
        .gap(6.0)
        .child(
            row()
                .w_full()
                .items_center()
                .child(
                    text("TEAM".to_string())
                        .grow(1.0)
                        .font(rune::tok::TextStyle::new(9.0, 700.0))
                        .color(ink("#71717a")),
                )
                .child(
                    text(format!("{total}/12 workers"))
                        .font(rune::tok::TextStyle::new(8.5, 500.0))
                        .color(ink("#71717a")),
                ),
        )
        .child(grid)
        .child(
            text("Each unit is a separate slot with its own assignments and usage.".to_string())
                .font(rune::tok::TextStyle::new(8.5, 400.0))
                .color(ink("#52525b")),
        )
}

fn toggle_row<S: ProjectsHost + 'static>(
    key: &str,
    label: &str,
    value: bool,
    on_press: impl Fn(&mut S) + 'static,
) -> El {
    row()
        .key(key)
        .w_full()
        .items_center()
        .gap(6.0)
        .py(2.0)
        .radius(5.0)
        .role("switch")
        .focusable(true)
        .label(label)
        .hover(ink("#ffffff06"))
        .on_press_enter(on_press)
        .child(
            text(label.to_string())
                .grow(1.0)
                .font(rune::tok::TextStyle::new(9.5, 500.0))
                .color(ink("#a1a1aa")),
        )
        .child(
            text(if value { "On" } else { "Off" }.to_string())
                .px(7.0)
                .py(2.0)
                .radius(5.0)
                .font(rune::tok::TextStyle::new(8.5, 700.0))
                .color(if value {
                    ink("#e4e4e7")
                } else {
                    ink("#71717a")
                })
                .fill(if value {
                    ink("#ffffff14")
                } else {
                    ink("#ffffff06")
                }),
        )
}

fn schedule_picker<S: ProjectsHost + 'static>(d: &NewProjectDialog) -> El {
    let mut start_modes = row().w_full().gap(4.0);
    for (mode, label) in [
        ("now", "Start now"),
        ("scheduled", "Schedule"),
        ("manual", "Manual"),
    ] {
        let active = d.start_mode == mode;
        let value = mode.to_string();
        start_modes = start_modes.child(
            text(label.to_string())
                .key(format!("new-project-start-{mode}"))
                .grow(1.0)
                .h(26.0)
                .center()
                .radius(6.0)
                .font(rune::tok::TextStyle::new(9.5, 600.0))
                .color(if active {
                    ink("#f4f4f5")
                } else {
                    ink("#71717a")
                })
                .fill(if active {
                    ink("#ffffff12")
                } else {
                    ink("#ffffff04")
                })
                .role("radio")
                .label(label)
                .focusable(true)
                .focus_selected(active)
                .on_press_enter(move |s: &mut S| {
                    s.projects_mut().dialog.start_mode = value.clone();
                }),
        );
    }
    let date = rune::text_input(&d.start_date, dialog_style(10.5, 400.0))
        .key("new-project-start-date")
        .single_line()
        .grow(1.0)
        .radius(7.0)
        .px(8.0)
        .py(5.0)
        .fill(ink("#00000066"))
        .border(1.0, ink("#ffffff14"))
        .border_layout()
        .placeholder("YYYY-MM-DD", ink("#52525b"))
        .on_edit(|s: &mut S| &mut s.projects_mut().dialog.start_date);
    let time = rune::text_input(&d.start_time, dialog_style(10.5, 400.0))
        .key("new-project-start-time")
        .single_line()
        .w(88.0)
        .radius(7.0)
        .px(8.0)
        .py(5.0)
        .fill(ink("#00000066"))
        .border(1.0, ink("#ffffff14"))
        .border_layout()
        .placeholder("HH:MM", ink("#52525b"))
        .on_edit(|s: &mut S| &mut s.projects_mut().dialog.start_time);
    let mut repeat_row = row().w_full().gap(3.0);
    for (value, label) in [
        ("none", "Never"),
        ("daily", "Daily"),
        ("weekly", "Weekly"),
        ("monthly", "Monthly"),
    ] {
        let active = d.repeat == value;
        let value_owned = value.to_string();
        repeat_row = repeat_row.child(
            text(label.to_string())
                .key(format!("new-project-repeat-{value}"))
                .grow(1.0)
                .h(24.0)
                .center()
                .radius(5.0)
                .font(rune::tok::TextStyle::new(8.5, 600.0))
                .color(if active {
                    ink("#f4f4f5")
                } else {
                    ink("#71717a")
                })
                .fill(if active {
                    ink("#ffffff12")
                } else {
                    ink("#ffffff04")
                })
                .role("radio")
                .label(label)
                .focusable(true)
                .focus_selected(active)
                .on_press_enter(move |s: &mut S| {
                    let d = &mut s.projects_mut().dialog;
                    d.repeat = value_owned.clone();
                    d.repeat_active = value_owned != "none";
                }),
        );
    }
    let review = d.review_plan;
    let auto = d.auto_plan;
    col()
        .w_full()
        .gap(7.0)
        .child(
            text("START & REPEAT".to_string())
                .font(rune::tok::TextStyle::new(9.0, 700.0))
                .color(ink("#71717a")),
        )
        .child(start_modes)
        .child(if d.start_mode == "scheduled" {
            row().w_full().gap(5.0).child(date).child(time)
        } else {
            rune::el().size(0.0, 0.0).inert()
        })
        .child(repeat_row)
        .child(toggle_row::<S>(
            "new-project-auto-plan",
            "Draft the plan with the orchestrator",
            auto,
            |s: &mut S| {
                let d = &mut s.projects_mut().dialog;
                d.auto_plan = !d.auto_plan;
            },
        ))
        .child(toggle_row::<S>(
            "new-project-review-plan",
            "Review the plan before work starts",
            review,
            |s: &mut S| {
                let d = &mut s.projects_mut().dialog;
                d.review_plan = !d.review_plan;
            },
        ))
        .child(
            text(if review {
                "Plan review is on — the team waits for Start team before working."
            } else {
                "The team starts automatically when the plan is ready."
            })
            .w_full()
            .font(rune::tok::TextStyle::new(9.0, 400.0))
            .color(ink("#52525b")),
        )
}

/// The live New Project dialog from the original design:
/// a 460 pt two-step card over a 60% blurred backdrop. Step 1 creates
/// nothing; step 2 registers the workspace, creates its first chat, and (in
/// group mode) the durable team board. The card never exceeds the window:
/// its body scrolls while the head and actions stay pinned.
pub fn new_project_dialog<S: ProjectsHost + 'static>(s: &ProjectsState, w: f32, h: f32) -> El {
    let d = &s.dialog;
    if !d.open {
        return col().key("new-project-empty");
    }
    let busy = d.busy;
    let step = d.step.clamp(1, 2);
    let panel_w = 460.0f32.min((w - 32.0).max(0.0));
    // Keep the sheet inside the window. The head and progress stay pinned at
    // the top, the actions stay pinned at the bottom, and only the middle
    // scrolls — a short window must never hide Close / Back / Create.
    let max_card_h = (h - 32.0).max(300.0);
    let error_h = if d.error.is_some() { 30.0 } else { 0.0 };
    let body_cap = (max_card_h - 120.0 - error_h).max(120.0);
    let path = d.path.text.trim().to_string();
    let path_empty = path.is_empty();
    let task_empty = d.task.text.trim().is_empty();
    let group = d.mode == NewProjectMode::Group;
    let review = d.review_plan;

    let step_icon = if step == 1 {
        crate::icons::folder_open(12.0, ink("#a1a1aa"))
    } else {
        crate::icons::sparkles(12.0, ink("#a1a1aa"))
    };
    let mut close = rune::el()
        .key("new-project-close")
        .size(24.0, 24.0)
        .radius(6.0)
        .center()
        .role("button")
        .focusable(!busy)
        .label("Close")
        .hover(ink("#ffffff14"))
        .hover_group()
        .on_press_enter(|s: &mut S| close_new_project(s.projects_mut()))
        .child(
            rune::el()
                .key("new-project-close-icon")
                .size(13.0, 13.0)
                .inert()
                .group_color(ink("#ffffff"))
                .shape(crate::icons::x(13.0, ink("#71717a"))),
        );
    if busy {
        close = close.opacity(0.4);
    }
    let head = row()
        .key("new-project-head")
        .w_full()
        .items_center()
        .justify_between()
        .px(16.0)
        .pt(14.0)
        .pb(8.0)
        .child(
            row()
                .key("new-project-head-copy")
                .items_center()
                .gap(8.0)
                .child(
                    rune::el()
                        .key("new-project-step-icon")
                        .size(24.0, 24.0)
                        .radius(8.0)
                        .border(1.0, ink("#ffffff14"))
                        .border_layout()
                        .fill(ink("#ffffff09"))
                        .center()
                        .child(
                            rune::el()
                                .key("new-project-step-glyph")
                                .size(12.0, 12.0)
                                .inert()
                                .shape(step_icon),
                        ),
                )
                .child(
                    text(
                        if step == 1 {
                            "New project · Folder"
                        } else {
                            "New project · Task"
                        }
                        .to_string(),
                    )
                    .key("new-project-eyebrow")
                    .font({
                        let mut style = dialog_style(10.0, 600.0);
                        style.tracking = 1.0;
                        style
                    })
                    .color(ink("#71717a")),
                ),
        )
        .child(close);

    let bar = |key: &str, on: bool| {
        rune::el().key(key).h(2.0).grow(1.0).radius(1.0).fill(rgba(
            1.0,
            1.0,
            1.0,
            if on { 0.55 } else { 0.10 },
        ))
    };
    let progress = row()
        .key("new-project-progress")
        .w_full()
        .items_center()
        .gap(6.0)
        .px(16.0)
        .pb(12.0)
        .child(bar("new-project-bar-1", step >= 1))
        .child(bar("new-project-bar-2", step >= 2))
        .child(
            text(format!("{step}/2"))
                .key("new-project-step-count")
                .ml(4.0)
                .font(crate::motion::tabular(dialog_style(9.0, 400.0)))
                .color(ink("#52525b")),
        );

    let name = rune::text_input(&d.name, dialog_style(12.5, 400.0))
        .key("new-project-name")
        .single_line()
        .w_full()
        .radius(8.0)
        .px(12.0)
        .py(8.0)
        .fill(ink("#00000066"))
        .border(1.0, ink("#ffffff1a"))
        .border_layout()
        // `focus:border-white/25`, drawn inside the border like the CSS box.
        .focus_within_ring(1.0, -1.0, ink("#ffffff40"))
        .placeholder("Project name", ink("#52525b"))
        .label("Project name")
        .caret(ink("#e4e4e7"), crate::motion::TEXT_SELECTION)
        .on_edit(|s: &mut S| &mut s.projects_mut().dialog.name)
        .on_submit(|s: &mut S, _tx: &mut rune::Tx| new_project_next(s.projects_mut()));
    let path_input = rune::text_input(&d.path, dialog_style(11.5, 400.0).mono())
        .key("new-project-path")
        .single_line()
        .w_full()
        .radius(8.0)
        .px(12.0)
        .py(8.0)
        .fill(ink("#00000066"))
        .border(1.0, ink("#ffffff1a"))
        .border_layout()
        .focus_within_ring(1.0, -1.0, ink("#ffffff40"))
        .placeholder("Or paste a folder path", ink("#52525b"))
        .label("Project folder")
        .caret(ink("#e4e4e7"), crate::motion::TEXT_SELECTION)
        .on_edit(|s: &mut S| &mut s.projects_mut().dialog.path)
        .on_submit(|s: &mut S, _tx: &mut rune::Tx| new_project_next(s.projects_mut()));
    let browse_border = d
        .hover
        .border("new-project-browse-border", ink("#ffffff1a"));
    let set_browse_border = browse_border.clone();
    let browse = row()
        .key("new-project-browse")
        .w_full()
        .items_center()
        .gap(8.0)
        .px(12.0)
        .py(8.0)
        .radius(8.0)
        .fill(ink("#ffffff08"))
        .border(1.0, ink("#ffffff1a"))
        .border_layout()
        .live_border(browse_border.smooth(crate::motion::HOVER_SPRING))
        .role("button")
        .focusable(true)
        .label("Choose a folder")
        .help("Choose a folder")
        .hover_group()
        .on_hover_change(move |_s: &mut S, inside, tx| {
            set_browse_border.set(if inside {
                ink("#ffffff40")
            } else {
                ink("#ffffff1a")
            });
            tx.live_only();
        })
        .on_press_tx_enter(|s: &mut S, tx: &mut rune::Tx| pick_project_folder::<S>(s, tx))
        .child(
            rune::el()
                .key("new-project-browse-icon")
                .size(13.0, 13.0)
                .inert()
                .group_color(ink("#e4e4e7"))
                .shape(crate::icons::folder_open(13.0, ink("#a1a1aa"))),
        )
        .child(
            text(if path_empty {
                "Choose folder…".to_string()
            } else {
                d.path.text.clone()
            })
            .key("new-project-browse-label")
            .grow(1.0)
            .min_w(0.0)
            .truncate()
            .font(dialog_style(12.0, 400.0))
            .color(ink("#a1a1aa"))
            .group_color(ink("#e4e4e7")),
        );

    let cancel = row()
        .key("new-project-cancel")
        .role("button")
        .focusable(!busy)
        .label("Cancel")
        .px(12.0)
        .py(6.0)
        .radius(8.0)
        .hover(ink("#ffffff0d"))
        .hover_group()
        .on_press_enter(|s: &mut S| close_new_project(s.projects_mut()))
        .child(
            text("Cancel".to_string())
                .key("new-project-cancel-label")
                .font(dialog_style(12.0, 400.0))
                .color(ink("#71717a"))
                .group_color(ink("#e4e4e7")),
        );
    let mut next = row()
        .key("new-project-next")
        .role("button")
        .focusable(!busy && !path_empty)
        .label("Next")
        .items_center()
        .gap(6.0)
        .px(14.0)
        .py(6.0)
        .radius(8.0)
        .fill(ink("#ffffff"))
        .hover(ink("#e4e4e7"))
        .child(
            text("Next".to_string())
                .key("new-project-next-label")
                .font(dialog_style(12.0, 600.0))
                .color(ink("#0a0a0d")),
        )
        .child(
            rune::el()
                .key("new-project-next-icon")
                .size(12.0, 12.0)
                .inert()
                .shape(crate::icons::arrow_right(12.0, ink("#0a0a0d"))),
        );
    if busy || path_empty {
        // The reference UI's disabled Next takes no press; the inputs' Enter still calls
        // `next()` and reports the missing folder.
        next = next.opacity(0.4);
    } else {
        next = next.on_press_enter(|s: &mut S| new_project_next(s.projects_mut()));
    }

    let step_one = col()
        .key("new-project-step-1")
        .w_full()
        .gap(10.0)
        .px(16.0)
        .pb(16.0)
        .transition(crate::motion::project_step_enter())
        .child(name)
        .child(browse)
        .child(path_input);

    let mode_button = |mode: NewProjectMode, key: &str| {
        let selected = d.mode == mode;
        let group_mode = mode == NewProjectMode::Group;
        let title = if group_mode {
            "Group project"
        } else {
            "Solo chat"
        };
        let desc = if group_mode {
            "Team board, agents, approvals"
        } else {
            "One chat, prompt ready"
        };
        let glyph = if group_mode {
            crate::icons::users(13.0, ink("#a1a1aa"))
        } else {
            crate::icons::sparkles(13.0, ink("#a1a1aa"))
        };
        let rest = if selected {
            ink("#ffffff40")
        } else {
            ink("#ffffff14")
        };
        let mut card = row()
            .key(key)
            .grow(1.0)
            .min_w(0.0)
            .items_start()
            .gap(8.0)
            .px(10.0)
            .py(8.0)
            .radius(8.0)
            .border(1.0, rest)
            .border_layout()
            .fill(if selected {
                ink("#ffffff13")
            } else {
                ink("#ffffff05")
            })
            .role("radio")
            .focusable(!busy)
            .focus_selected(selected)
            .label(title)
            .on_press_enter(move |s: &mut S| new_project_mode(s.projects_mut(), mode))
            .child(
                rune::el()
                    .key(format!("{key}-icon"))
                    .size(13.0, 13.0)
                    .mt(2.0)
                    .inert()
                    .shape(glyph),
            )
            .child(
                col()
                    .key(format!("{key}-copy"))
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(0.0)
                    .child(
                        text(title.to_string())
                            .key(format!("{key}-title"))
                            .font(dialog_style(11.0, 600.0))
                            .color(ink("#e4e4e7")),
                    )
                    .child(
                        text(desc.to_string())
                            .key(format!("{key}-desc"))
                            .font(dialog_snug(9.0, 400.0))
                            .color(ink("#52525b")),
                    ),
            );
        if !selected {
            // `hover:border-white/15`; the selected card keeps its .25 edge.
            let live = d.hover.border(format!("{key}-border"), ink("#ffffff14"));
            let set = live.clone();
            card = card
                .live_border(live.smooth(crate::motion::HOVER_SPRING))
                .on_hover_change(move |_s: &mut S, inside, tx| {
                    set.set(if inside {
                        ink("#ffffff26")
                    } else {
                        ink("#ffffff14")
                    });
                    tx.live_only();
                });
        }
        card
    };
    let modes = row()
        .key("new-project-mode")
        .w_full()
        .gap(6.0)
        .role("radiogroup")
        .label("Project mode")
        .focus_group()
        .child(mode_button(NewProjectMode::Group, "new-project-mode-group"))
        .child(mode_button(NewProjectMode::Solo, "new-project-mode-solo"));

    let summary = row()
        .key("new-project-summary")
        .w_full()
        .items_center()
        .gap(9.0)
        .radius(8.0)
        .border(1.0, ink("#ffffff12"))
        .border_layout()
        .fill(ink("#ffffff06"))
        .px(10.0)
        .py(8.0)
        .child(
            rune::el()
                .key("new-project-summary-icon")
                .size(26.0, 26.0)
                .radius(7.0)
                .border(1.0, ink("#ffffff10"))
                .border_layout()
                .fill(ink("#ffffff06"))
                .center()
                .inert()
                .shape(crate::icons::folder_open(12.0, ink("#a1a1aa"))),
        )
        .child(
            col()
                .key("new-project-summary-copy")
                .grow(1.0)
                .min_w(0.0)
                .gap(0.0)
                .child(
                    text(if d.name.text.trim().is_empty() {
                        "Untitled project".to_string()
                    } else {
                        d.name.text.trim().to_string()
                    })
                    .key("new-project-summary-name")
                    .truncate()
                    .font(dialog_style(12.0, 500.0))
                    .color(ink("#e4e4e7")),
                )
                .child(
                    text(path.clone())
                        .key("new-project-summary-path")
                        .truncate()
                        .font(dialog_style(9.5, 400.0).mono())
                        .color(ink("#52525b")),
                ),
        );

    let mut task_style = dialog_style(12.0, 400.0);
    task_style.line_height = 19.5;
    let task = rune::text_input(&d.task, task_style)
        .key("new-project-task")
        .w_full()
        .h(104.0)
        .radius(8.0)
        .px(12.0)
        .py(10.0)
        .fill(ink("#00000066"))
        .border(1.0, ink("#ffffff1a"))
        .border_layout()
        .focus_within_ring(1.0, -1.0, ink("#ffffff40"))
        .placeholder(
            if group {
                "What should the team build?"
            } else {
                "What should Stark work on? (optional)"
            },
            ink("#52525b"),
        )
        .label(if group {
            "What should the team build?"
        } else {
            "What should Stark work on?"
        })
        .caret(ink("#e4e4e7"), crate::motion::TEXT_SELECTION)
        .on_edit(|s: &mut S| &mut s.projects_mut().dialog.task);
    let task_field = col()
        .key("new-project-task-field")
        .w_full()
        .gap(5.0)
        .child(
            row()
                .key("new-project-task-head")
                .w_full()
                .items_center()
                .gap(6.0)
                .child(
                    text("WHAT TO BUILD".to_string())
                        .grow(1.0)
                        .font(rune::tok::TextStyle::new(9.0, 700.0))
                        .color(ink("#71717a")),
                )
                .child(
                    text(if group { "Required" } else { "Optional" }.to_string())
                        .font(rune::tok::TextStyle::new(8.5, 500.0))
                        .color(ink("#52525b")),
                ),
        )
        .child(task);
    let info = text(
        if group && review {
            "The board is created in this folder. The team drafts the plan first, then waits for you to press Start team before any work begins."
        } else if group {
            "The board is created in this folder. The team starts working as soon as the plan is ready."
        } else {
            "Opens the workspace with a normal chat and this prompt already in the dock."
        }
        .to_string(),
    )
    .key("new-project-info")
    .w_full()
    .wrap()
    .radius(8.0)
    .border(1.0, ink("#ffffff0f"))
    .border_layout()
    .fill(ink("#ffffff05"))
    .px(10.0)
    .py(8.0)
    .font(dialog_snug(9.5, 400.0))
    .color(ink("#52525b"));

    let mut back = row()
        .key("new-project-back")
        .role("button")
        .focusable(!busy)
        .label("Back")
        .items_center()
        .gap(4.0)
        .px(10.0)
        .py(6.0)
        .radius(8.0)
        .hover(ink("#ffffff0d"))
        .hover_group()
        .on_press_enter(|s: &mut S| new_project_back(s.projects_mut()))
        .child(
            rune::el()
                .key("new-project-back-icon")
                .size(12.0, 12.0)
                .inert()
                .group_color(ink("#e4e4e7"))
                .shape(crate::icons::arrow_left(12.0, ink("#71717a"))),
        )
        .child(
            text("Back".to_string())
                .key("new-project-back-label")
                .font(dialog_style(11.5, 400.0))
                .color(ink("#71717a"))
                .group_color(ink("#e4e4e7")),
        );
    if busy {
        back = back.opacity(0.4);
    }
    let create_label = if group {
        "Create project"
    } else {
        "Create chat"
    };
    let disabled = busy || (group && task_empty);
    let mut create_icon = rune::el()
        .key("new-project-create-icon")
        .size(12.0, 12.0)
        .inert()
        .shape(if busy {
            crate::icons::loader(12.0, ink("#0a0a0d"))
        } else {
            crate::icons::plus(12.0, ink("#0a0a0d"))
        });
    if busy {
        // The reference UI's `Loader2 animate-spin`: one linear turn per second.
        create_icon = create_icon.looping(rune::LoopSpec::rotation(1.0));
    }
    let mut create = row()
        .key("new-project-create")
        .role("button")
        .focusable(!disabled)
        .label(create_label)
        .items_center()
        .gap(6.0)
        .px(14.0)
        .py(6.0)
        .radius(8.0)
        .fill(ink("#ffffff"))
        .hover(ink("#e4e4e7"))
        .child(create_icon)
        .child(
            text(create_label.to_string())
                .key("new-project-create-label")
                .font(dialog_style(12.0, 600.0))
                .color(ink("#0a0a0d")),
        );
    if disabled {
        create = create.opacity(0.4);
    } else {
        create = create.on_press_enter(|s: &mut S| create_new_project(s.projects_mut()));
    }

    let step_two = col()
        .key("new-project-step-2")
        .w_full()
        .gap(10.0)
        .px(16.0)
        .pb(16.0)
        .transition(crate::motion::project_step_enter())
        .child(summary)
        .child(task_field)
        .child(modes)
        .child(if group {
            team_picker::<S>(s, d)
        } else {
            rune::el().size(0.0, 0.0).inert()
        })
        .child(if group {
            schedule_picker::<S>(d)
        } else {
            rune::el().size(0.0, 0.0).inert()
        })
        .child(info);

    let body = col()
        .key(format!("new-project-body-{step}"))
        .w_full()
        .min_h(0.0)
        .max_h(body_cap)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .scroll_fade(rune::ScrollFade::strength(16.0))
        .child(if step == 1 { step_one } else { step_two });

    let footer_row = |key: &str, spread: bool| {
        let mut bar = row()
            .key(key)
            .w_full()
            .items_center()
            .gap(8.0)
            .px(16.0)
            .pt(10.0)
            .pb(14.0)
            .border_sides([1.0, 0.0, 0.0, 0.0], ink("#ffffff10"))
            .border_layout();
        if spread {
            bar = bar.justify_between();
        } else {
            bar = bar.justify_end();
        }
        bar
    };
    let footer = if step == 1 {
        footer_row("new-project-step-1-actions", false)
            .child(if busy { cancel.opacity(0.4) } else { cancel })
            .child(next)
    } else {
        footer_row("new-project-step-2-actions", true)
            .child(back)
            .child(create)
    };

    let mut card = col()
        .key("new-project-card")
        .w(panel_w)
        .max_h(max_card_h)
        .radius(16.0)
        .fill(ink("#141419f2"))
        .border(1.0, ink("#ffffff14"))
        .border_layout()
        .clip_rounded(16.0)
        .backdrop_blur(24.0)
        .box_shadow(rune::Shadow {
            x: 0.0,
            y: 25.0,
            blur: 50.0,
            spread: -12.0,
            color: rgba(0.0, 0.0, 0.0, 0.25),
            inset: false,
        })
        .transition(crate::motion::session_flow_enter())
        .hover_motion_within(crate::motion::HOVER, crate::motion::HOVER)
        .role("dialog")
        .label("New project")
        // The card is the modal root: the backdrop sits outside it, so a
        // backdrop press dismisses (the reference UI's `onMouseDown` check) while a press
        // on the card's own padding stays inside.
        .modal(true, |s: &mut S| close_new_project(s.projects_mut()))
        .child(head)
        .child(progress)
        .child(body);
    if let Some(error) = &d.error {
        // Outside the scroll viewport so a failed create is never hidden.
        card = card.child(
            text(error.clone())
                .key("new-project-error")
                .role("alert")
                .live_region(rune::LiveRegion::Assertive)
                .w_full()
                .wrap()
                .px(16.0)
                .pb(8.0)
                .font(dialog_style(11.0, 400.0))
                .color(ink("#f87171e6")),
        );
    }
    card = card.child(footer);

    rune::el()
        .key("new-project-backdrop")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(rgba(0.0, 0.0, 0.0, 0.60))
        .backdrop_blur(4.0)
        .center()
        .px(16.0)
        .py(16.0)
        .transition(crate::motion::backdrop_enter())
        .child(card)
}

/// One project card. `prefix` namespaces keys (`projects` board vs
/// `side-projects` section); `compact` tightens padding/type for the rail.
fn menu_row<S: ProjectsHost + 'static>(
    key: &str,
    label: &str,
    danger: bool,
    on_press: impl Fn(&mut S) + 'static,
) -> El {
    text(label.to_string())
        .key(key.to_string())
        .w_full()
        .px(9.0)
        .py(5.0)
        .radius(6.0)
        .font(rune::tok::TextStyle::new(10.5, 500.0))
        .color(if danger {
            ink("#fda4af")
        } else {
            ink("#d4d4d8")
        })
        .hover(ink("#ffffff0d"))
        .role("menuitem")
        .focusable(true)
        .on_press_enter(on_press)
}

fn project_card<S: ProjectsHost + 'static>(
    prefix: &str,
    p: &GroupProject,
    compact: bool,
    s: &ProjectsState,
) -> El {
    let (pad_x, pad_y, title_size) = if compact {
        (11.0, 10.0, 11.5)
    } else {
        (14.0, 12.0, 13.0)
    };
    let open_id = p.id.clone();
    let menu_id = p.id.clone();
    let status = p.status.to_ascii_lowercase();
    let dot = match status.as_str() {
        "running" | "doing" | "active" | "planning" => "#7dd3fc",
        "done" | "complete" | "completed" => "#6ee7b7",
        "plan_ready" => "#c4b5fd",
        "scheduled" => "#93c5fd",
        "failed" | "error" | "blocked" => "#f87171",
        "paused" => "#fcd34d",
        _ => "#52525b",
    };
    let status_label = match status.as_str() {
        "running" | "doing" | "active" | "planning" => "running",
        "done" | "complete" | "completed" => "done",
        "plan_ready" => "plan ready",
        "scheduled" => "scheduled",
        "failed" | "error" | "blocked" => "failed",
        "paused" => "paused",
        _ if p.status.trim().is_empty() => "idle",
        _ => p.status.as_str(),
    };
    let status_color = if p.typing {
        "#7ee0a8"
    } else {
        match status.as_str() {
            "running" | "doing" | "active" | "planning" => "#7dd3fc",
            "done" | "complete" | "completed" => "#6ee7b7",
            "plan_ready" => "#c4b5fd",
            "scheduled" => "#93c5fd",
            "failed" | "error" | "blocked" => "#f87171",
            "paused" => "#fcd34d",
            _ => "#a1a1aa",
        }
    };
    let waiting = p.waiting > 0;
    let menu_open = s.menu.as_deref() == Some(p.id.as_str());
    let busy = s
        .action_busy
        .as_deref()
        .is_some_and(|value| value.ends_with(&format!(":{}", p.id)));
    let mut card = col()
        .key(format!("{prefix}-{id}", id = p.id))
        .w_full()
        .gap(7.0)
        .radius(11.0)
        .fill(ink(if menu_open || waiting {
            "#ffffff0a"
        } else {
            "#ffffff05"
        }))
        .border(
            1.0,
            ink(if menu_open || waiting {
                "#ffffff24"
            } else {
                "#ffffff10"
            }),
        )
        .px(pad_x)
        .py(pad_y)
        .border_layout()
        .role("button")
        .focusable(true)
        .label(format!("Open project {}", p.title))
        .focus_ring(2.0, 2.0, ink("#ffffff8c"))
        .hover(ink("#ffffff0f"))
        .on_press_enter(move |s: &mut S| {
            let projects = s.projects_mut();
            let (host, port) = (projects.host.clone(), projects.port);
            projects.group.open(host, port, open_id.clone());
        })
        .child(
            row()
                .key(format!("{prefix}-{id}-head", id = p.id))
                .w_full()
                .items_center()
                .gap(7.0)
                .child(rune::el().size(6.0, 6.0).radius(3.0).fill(ink(dot)))
                .child(
                    text(p.title.clone())
                        .key(format!("{prefix}-{id}-title", id = p.id))
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate()
                        .font(rune::tok::TextStyle::new(title_size, 600.0))
                        .color(ink("#e4e4e7")),
                )
                .child(
                    text(if busy {
                        "…".to_string()
                    } else {
                        "⋯".to_string()
                    })
                    .key(format!("{prefix}-{id}-menu", id = p.id))
                    .size(20.0, 20.0)
                    .center()
                    .radius(5.0)
                    .font(rune::tok::TextStyle::new(13.0, 700.0))
                    .color(ink("#a1a1aa"))
                    .hover(ink("#ffffff14"))
                    .role("button")
                    .label(format!("Manage {}", p.title))
                    .focusable(true)
                    .on_press_enter(move |s: &mut S| {
                        let projects = s.projects_mut();
                        projects.menu = if projects.menu.as_deref() == Some(menu_id.as_str()) {
                            None
                        } else {
                            Some(menu_id.clone())
                        };
                        projects.confirm_delete = None;
                    }),
                ),
        )
        .child(progress_bar(
            &format!("{prefix}-{id}", id = p.id),
            p.fraction(),
            dot,
        ))
        .child(
            row()
                .w_full()
                .items_center()
                .gap(6.0)
                .child(
                    text(if p.total == 0 {
                        "No items yet".to_string()
                    } else {
                        format!("{} of {} items", p.done, p.total)
                    })
                    .key(format!("{prefix}-{id}-counts", id = p.id))
                    .grow(1.0)
                    .font(rune::tok::TextStyle::new(9.5, 400.0))
                    .color(ink("#71717a")),
                )
                .child(
                    text(if p.typing {
                        "replying".to_string()
                    } else {
                        status_label.to_string()
                    })
                    .key(format!("{prefix}-{id}-status", id = p.id))
                    .px(5.0)
                    .py(1.0)
                    .radius(4.0)
                    .font(rune::tok::TextStyle::new(8.5, 600.0))
                    .color(ink(status_color))
                    .fill(ink(if p.typing {
                        "#6ee7b714"
                    } else {
                        "#ffffff08"
                    })),
                )
                .child(
                    text(format!("{}%", (p.fraction() * 100.0).round() as i64))
                        .font(rune::tok::TextStyle::new(9.5, 600.0).mono())
                        .color(ink("#a1a1aa")),
                ),
        );
    if !p.last_body.is_empty() {
        let body: String = p.last_body.chars().take(94).collect();
        let who = crate::group::ui::actor_label(&p.last_from);
        let mut faces = row().items_center().gap(0.0);
        for (index, name) in p.participants.iter().take(3).enumerate() {
            let color = if index % 2 == 0 { "#1f2937" } else { "#27272a" };
            faces = faces.child(
                rune::el()
                    .size(17.0, 17.0)
                    .radius(9.0)
                    .center()
                    .fill(ink(color))
                    .border(1.0, ink("#0a0a0d"))
                    .border_layout()
                    .child(
                        text(crate::group::ui::initials(name))
                            .font(rune::tok::TextStyle::new(7.0, 750.0))
                            .color(ink("#d4d4d8")),
                    ),
            );
        }
        if p.participants.len() > 3 {
            faces = faces.child(
                text(format!("+{}", p.participants.len() - 3))
                    .font(rune::tok::TextStyle::new(7.5, 650.0))
                    .color(ink("#71717a"))
                    .ml(3.0),
            );
        }
        card = card.child(
            row()
                .key(format!("{prefix}-{id}-last", id = p.id))
                .w_full()
                .items_center()
                .gap(6.0)
                .child(faces)
                .child(
                    text(format!("{who}: {body}"))
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate()
                        .font(rune::tok::TextStyle::new(9.0, 400.0))
                        .color(ink("#71717a")),
                ),
        );
    }
    if p.waiting > 0 {
        card = card.child(
            text(format!("{} waiting", p.waiting))
                .key(format!("{prefix}-{id}-waiting", id = p.id))
                .self_start()
                .font(rune::tok::TextStyle::new(9.0, 600.0))
                .px(6.0)
                .py(2.0)
                .radius(5.0)
                .fill(ink("#ffffff10"))
                .color(ink("#fcd34d")),
        );
    }
    if p.repeat_active {
        card = card.child(
            text(format!("{} · cycle {}", p.repeat_label(), p.cycle.max(1)))
                .font(rune::tok::TextStyle::new(8.5, 500.0))
                .color(ink("#93c5fd")),
        );
    }
    if menu_open {
        let id_open = p.id.clone();
        let id_start = p.id.clone();
        let id_pause = p.id.clone();
        let id_stop = p.id.clone();
        let id_edit = p.id.clone();
        let id_trash = p.id.clone();
        let confirm = s.confirm_delete.as_deref() == Some(p.id.as_str());
        let mut menu = col()
            .key(format!("{prefix}-{id}-actions", id = p.id))
            .w_full()
            .gap(1.0)
            .padding(3.0)
            .radius(8.0)
            .fill(ink("#131318"))
            .border(1.0, ink("#ffffff14"))
            .border_layout()
            .child(menu_row::<S>(
                &format!("{prefix}-{id}-open", id = p.id),
                "Open project",
                false,
                move |s: &mut S| {
                    let projects = s.projects_mut();
                    let (host, port) = (projects.host.clone(), projects.port);
                    projects.menu = None;
                    projects.group.open(host, port, id_open.clone());
                },
            ));
        if p.can_start() {
            menu = menu.child(menu_row::<S>(
                &format!("{prefix}-{id}-start", id = p.id),
                if p.status == "paused" {
                    "Resume"
                } else {
                    "Start now"
                },
                false,
                move |s: &mut S| {
                    project_action(s.projects_mut(), &id_start, "start");
                },
            ));
        }
        if p.is_running() {
            menu = menu
                .child(menu_row::<S>(
                    &format!("{prefix}-{id}-pause", id = p.id),
                    "Pause",
                    false,
                    move |s: &mut S| {
                        project_action(s.projects_mut(), &id_pause, "pause");
                    },
                ))
                .child(menu_row::<S>(
                    &format!("{prefix}-{id}-stop", id = p.id),
                    "Stop",
                    false,
                    move |s: &mut S| {
                        project_action(s.projects_mut(), &id_stop, "stop");
                    },
                ));
        }
        if p.status == "done" {
            let id_restart = p.id.clone();
            menu = menu.child(menu_row::<S>(
                &format!("{prefix}-{id}-restart", id = p.id),
                "Run again",
                false,
                move |s: &mut S| {
                    project_action(s.projects_mut(), &id_restart, "restart");
                },
            ));
        }
        menu = menu
            .child(menu_row::<S>(
                &format!("{prefix}-{id}-edit", id = p.id),
                "Edit project…",
                false,
                move |s: &mut S| {
                    let projects = s.projects_mut();
                    projects.menu = None;
                    open_project_edit(projects, &id_edit);
                },
            ))
            .child(menu_row::<S>(
                &format!("{prefix}-{id}-trash", id = p.id),
                if confirm {
                    "Confirm move to Trash"
                } else {
                    "Move to Trash"
                },
                true,
                move |s: &mut S| {
                    let projects = s.projects_mut();
                    if projects.confirm_delete.as_deref() == Some(id_trash.as_str()) {
                        project_action(projects, &id_trash, "trash");
                    } else {
                        projects.confirm_delete = Some(id_trash.clone());
                    }
                },
            ));
        card = card.child(menu);
    }
    card
}

fn p_waiting_note(s: &ProjectsState) -> bool {
    s.projects.iter().any(|p| p.waiting > 0)
}

/// 4pt progress track with a fractional fill. The fill width is a fraction of
/// The track: implemented as a row where the fill grows and a spacer takes
/// The rest, so no absolute measuring is needed. `stem` is the full key stem
/// (`projects-p1`, `side-projects-p1`) — the bar/fill/rest keys hang off it.
fn progress_bar(stem: &str, fraction: f32, color: &'static str) -> El {
    let fill = (fraction.clamp(0.0, 1.0) * 1000.0).round() / 10.0;
    row()
        .key(format!("{stem}-bar"))
        .w_full()
        .h(4.0)
        .radius(2.0)
        .fill(ink("#ffffff12"))
        .child(
            rune::el()
                .key(format!("{stem}-fill"))
                .h_full()
                .radius(2.0)
                .fill(ink(color))
                // Fractional width via flex weight out of 1000.
                .grow(fill.max(1.0))
                .min_h(0.0),
        )
        .child(
            rune::el()
                .key(format!("{stem}-rest"))
                .grow((1000.0 - fill).max(1.0)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_card_parses_live_preview_and_presence() {
        let p = GroupProject::from_json(&serde_json::json!({
            "id": "p1", "title": "Website", "status": "running",
            "items_done": 2, "items_total": 5,
            "participants": ["Developer 1", "UI 1"],
            "typing": true,
            "standup_minutes": 30,
            "next_standup_at": 1234.0,
            "last_message": {"from": "Developer 1", "body": "Schema is ready", "kind": "note", "ts": 99.0}
        }));
        assert_eq!(p.last_from, "Developer 1");
        assert_eq!(p.last_body, "Schema is ready");
        assert_eq!(p.participants.len(), 2);
        assert!(p.typing);
        assert_eq!(p.standup_minutes, 30);
        assert_eq!(p.next_standup_at, Some(1234.0));
    }

    #[test]
    fn project_parses_live_shape_and_fraction() {
        let v = serde_json::json!({
            "projects": [
                {"id": "p1", "title": "Website", "status": "doing",
                 "items_done": 3, "items_total": 4, "awaiting_approval": 1,
                 "milestones_done": 0, "milestones_total": 0},
                {"id": "p2", "goal": "Untitled goal", "status": "paused",
                 "items_done": 0, "items_total": 0,
                 "milestones_done": 1, "milestones_total": 2,
                 "awaiting_approval": 0},
            ],
            "scoped": false,
        });
        let snap = ProjectsSnapshot::from_json(&v);
        assert_eq!(snap.projects.len(), 2);
        assert_eq!(snap.projects[0].title, "Website");
        assert!((snap.projects[0].fraction() - 0.75).abs() < 1e-6);
        // Title falls back to goal; progress to milestones.
        assert_eq!(snap.projects[1].title, "Untitled goal");
        assert!((snap.projects[1].fraction() - 0.5).abs() < 1e-6);
    }

    #[test]
    fn empty_board_parses() {
        let snap =
            ProjectsSnapshot::from_json(&serde_json::json!({"projects": [], "scoped": false}));
        assert!(snap.projects.is_empty());
    }
}
