//! Group-project detail state and API. The modal/chat/rail live in this
//! module; `projects.rs` owns the board list and opens a detail here.

pub mod bridge;
pub mod chat;
pub mod data;
pub mod modal;
pub mod notes;
pub mod rail;
pub mod settings;
pub mod ui;

use std::sync::mpsc::{Receiver, Sender};

use data::{GroupDetail, GroupItem, GroupMessage};

/// The three rail tabs (`GroupProjectRail.tsx`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RailTab {
    #[default]
    Board,
    Team,
    Activity,
}

/// The composer's target/mention menu (`GroupProjectChat.tsx`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Menu {
    #[default]
    None,
    Target,
    Mention,
}

struct GroupMsg {
    detail: Result<GroupDetail, String>,
    /// An action (approval/op/message) rather than the periodic poll. Errors
    /// keep the visible detail and show the notice line.
    action: bool,
}

/// One in-flight agent's live chat draft. Fed by the same SSE feed the main
/// transcript uses, so the group room can show words before the final message
/// is posted.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GroupLive {
    pub chat_id: String,
    pub run_id: String,
    pub label: String,
    pub started_at: f64,
    pub text: String,
    pub reasoning: String,
    pub activity: String,
    pub finished: bool,
    updated_at_ms: f64,
}

struct GroupLiveMsg {
    chat_id: String,
    run_id: String,
    label: String,
    started_at: f64,
    frame: crate::stream::SseFrame,
}

/// All group-modal state. Owned by `ProjectsState` so the rail, board and
/// modal share one poll and one detail snapshot.
pub struct GroupState {
    pub host: String,
    pub port: u16,
    pub open_id: Option<String>,
    /// Project the route wants to open once the live Group list contains it.
    /// The modal stays unmounted while this is pending.
    pub pending_open: Option<String>,
    pub detail: Option<GroupDetail>,
    pub loading: bool,
    pub error: Option<String>,
    pub action_error: Option<String>,
    pub queued: Option<String>,
    pub path_note: Option<String>,
    pub busy_item: Option<String>,
    pub op_busy: Option<String>,
    pub show_rail: bool,
    pub rail_tab: RailTab,
    /// Board item expanded in the rail (`GroupProjectBoard` local state).
    pub board_open: Option<String>,
    /// Expanded item inside the board (separate from the open milestone).
    pub item_open: Option<String>,
    /// Details activity list open.
    pub show_activity: bool,
    pub filter: String,
    pub targets: Vec<String>,
    pub reply_to: Option<i64>,
    pub reply_preview: Option<(String, String)>,
    pub menu: Menu,
    /// Chat bodies expanded past the 260 pt clamp (`ChatBody` local state).
    pub expanded: std::collections::HashSet<String>,
    pub draft: rune::TextEdit,
    pub sending: bool,
    pub send_error: Option<String>,
    /// The owner's message is painted immediately; the server detail replaces
    /// it once the POST lands.
    pub pending_send: Option<GroupMessage>,
    /// Live token drafts keyed by chat id.
    pub live: std::collections::HashMap<String, GroupLive>,
    /// Canonical transcript for `session_view::timeline_area`, rebuilt by
    /// `bridge::sync` in the poll when the bridged inputs change (the
    /// `hosts` read it through `TimelineHost::transcript` for `gp:` sessions).
    pub canonical_transcript: Option<std::rc::Rc<opencode_kit::model::Transcript>>,
    /// Fingerprint `canonical_transcript` was built from (`bridge::fingerprint`).
    pub canonical_fp: u64,
    pub settings: settings::GroupSettingsState,
    pub activity_filter: String,
    pub show_past_cycles: bool,
    pub new_milestone: rune::TextEdit,
    pub new_milestone_open: bool,
    pub new_item: rune::TextEdit,
    pub new_item_milestone: Option<String>,
    pub item_drafts: std::collections::HashMap<String, rune::TextEdit>,
    pub editing_title: Option<String>,
    pub status_busy: Option<String>,
    pub selected_run: Option<crate::group::data::GroupRun>,
    pub trash_busy: bool,
    pub trash_inbox: Option<Receiver<Result<(), String>>>,
    pub pending_settings: bool,
    pub notes: crate::notes::NotesState,
    last_ok: f64,
    last_try: f64,
    /// Periodic detail fetch. Kept separate from `inbox` so a slow send or
    /// approval cannot freeze live chat updates.
    poll_inbox: Option<Receiver<GroupMsg>>,
    inbox: Option<Receiver<GroupMsg>>,
    live_inbox: Option<Receiver<GroupLiveMsg>>,
    live_tx: Option<Sender<GroupLiveMsg>>,
    live_threads: std::collections::HashSet<String>,
}

impl std::fmt::Debug for GroupState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GroupState")
            .field("open_id", &self.open_id)
            .field("detail", &self.detail.is_some())
            .field("loading", &self.loading)
            .field("show_rail", &self.show_rail)
            .finish()
    }
}

impl Clone for GroupState {
    fn clone(&self) -> Self {
        Self {
            host: self.host.clone(),
            port: self.port,
            open_id: self.open_id.clone(),
            pending_open: self.pending_open.clone(),
            detail: self.detail.clone(),
            loading: self.loading,
            error: self.error.clone(),
            action_error: self.action_error.clone(),
            queued: self.queued.clone(),
            path_note: self.path_note.clone(),
            busy_item: self.busy_item.clone(),
            op_busy: self.op_busy.clone(),
            show_rail: self.show_rail,
            rail_tab: self.rail_tab,
            board_open: self.board_open.clone(),
            item_open: self.item_open.clone(),
            show_activity: self.show_activity,
            filter: self.filter.clone(),
            targets: self.targets.clone(),
            reply_to: self.reply_to,
            reply_preview: self.reply_preview.clone(),
            menu: self.menu,
            expanded: self.expanded.clone(),
            draft: self.draft.clone(),
            sending: self.sending,
            send_error: self.send_error.clone(),
            pending_send: self.pending_send.clone(),
            live: self.live.clone(),
            canonical_transcript: self.canonical_transcript.clone(),
            canonical_fp: self.canonical_fp,
            settings: self.settings.clone(),
            activity_filter: self.activity_filter.clone(),
            show_past_cycles: self.show_past_cycles,
            new_milestone: self.new_milestone.clone(),
            new_milestone_open: self.new_milestone_open,
            new_item: self.new_item.clone(),
            new_item_milestone: self.new_item_milestone.clone(),
            item_drafts: self.item_drafts.clone(),
            editing_title: self.editing_title.clone(),
            status_busy: self.status_busy.clone(),
            selected_run: self.selected_run.clone(),
            trash_busy: self.trash_busy,
            trash_inbox: None,
            pending_settings: self.pending_settings,
            notes: self.notes.clone(),
            last_ok: self.last_ok,
            last_try: self.last_try,
            poll_inbox: None,
            inbox: None,
            live_inbox: None,
            live_tx: None,
            live_threads: self.live_threads.clone(),
        }
    }
}

impl Default for GroupState {
    fn default() -> Self {
        Self {
            host: crate::rune_transcript::api_host(),
            port: crate::rune_transcript::api_port(),
            open_id: None,
            pending_open: None,
            detail: None,
            loading: false,
            error: None,
            action_error: None,
            queued: None,
            path_note: None,
            busy_item: None,
            op_busy: None,
            show_rail: false,
            rail_tab: RailTab::Board,
            board_open: None,
            item_open: None,
            show_activity: true,
            filter: "everyone".to_string(),
            targets: vec!["all".to_string()],
            reply_to: None,
            reply_preview: None,
            menu: Menu::None,
            expanded: std::collections::HashSet::new(),
            draft: rune::TextEdit::new(""),
            sending: false,
            send_error: None,
            pending_send: None,
            live: std::collections::HashMap::new(),
            canonical_transcript: None,
            canonical_fp: 0,
            settings: settings::GroupSettingsState::default(),
            activity_filter: "all".to_string(),
            show_past_cycles: false,
            new_milestone: rune::TextEdit::new(""),
            new_milestone_open: false,
            new_item: rune::TextEdit::new(""),
            new_item_milestone: None,
            item_drafts: std::collections::HashMap::new(),
            editing_title: None,
            status_busy: None,
            selected_run: None,
            trash_busy: false,
            trash_inbox: None,
            pending_settings: false,
            notes: crate::notes::NotesState::default(),
            last_ok: 0.0,
            last_try: 0.0,
            poll_inbox: None,
            inbox: None,
            live_inbox: None,
            live_tx: None,
            live_threads: std::collections::HashSet::new(),
        }
    }
}

impl GroupState {
    pub fn is_open(&self) -> bool {
        self.open_id.is_some()
    }

    /// Open a project and load its detail immediately. Reopening the same
    /// project keeps the visible snapshot while the refresh runs.
    pub fn open(&mut self, host: String, port: u16, id: String) {
        self.host = host;
        self.port = port;
        self.open_id = Some(id.clone());
        self.pending_open = None;
        self.detail = None;
        self.loading = true;
        self.error = None;
        self.action_error = None;
        self.queued = None;
        self.path_note = None;
        self.busy_item = None;
        self.op_busy = None;
        self.show_rail = false;
        self.rail_tab = RailTab::Board;
        self.filter = "everyone".to_string();
        self.board_open = None;
        self.item_open = None;
        self.show_activity = true;
        self.targets = vec!["all".to_string()];
        self.reply_to = None;
        self.reply_preview = None;
        self.menu = Menu::None;
        self.expanded.clear();
        self.draft.text.clear();
        self.send_error = None;
        self.pending_send = None;
        self.live.clear();
        self.live_threads.clear();
        self.live_inbox = None;
        self.live_tx = None;
        self.poll_inbox = None;
        self.notes.host = self.host.clone();
        self.notes.port = port;
        self.settings = settings::GroupSettingsState::default();
        self.activity_filter = "all".to_string();
        self.show_past_cycles = false;
        self.new_milestone_open = false;
        self.new_milestone.text.clear();
        self.new_item.text.clear();
        self.new_item_milestone = None;
        self.item_drafts.clear();
        self.editing_title = None;
        self.status_busy = None;
        self.selected_run = None;
        self.trash_busy = false;
        self.trash_inbox = None;
        self.pending_settings = false;
        self.spawn_detail(id, false);
    }

    /// Open a project directly on its settings sheet. Used by the sidebar's
    /// Edit action; the sheet waits for the first detail snapshot.
    pub fn open_with_settings(&mut self, host: String, port: u16, id: String) {
        self.open(host, port, id);
        self.pending_settings = true;
    }

    pub fn close(&mut self) {
        self.open_id = None;
        self.pending_open = None;
        self.detail = None;
        self.loading = false;
        self.error = None;
        self.action_error = None;
        self.queued = None;
        self.path_note = None;
        self.busy_item = None;
        self.op_busy = None;
        self.sending = false;
        self.send_error = None;
        self.pending_send = None;
        self.reply_to = None;
        self.reply_preview = None;
        self.poll_inbox = None;
        self.inbox = None;
        self.live.clear();
        self.live_threads.clear();
        self.live_inbox = None;
        self.live_tx = None;
        self.notes.open = false;
        self.settings.open = false;
        self.selected_run = None;
    }

    fn spawn_detail(&mut self, id: String, _action: bool) {
        self.last_try = crate::clock::now_millis() as f64 / 1000.0;
        let (tx, rx) = std::sync::mpsc::channel();
        self.poll_inbox = Some(rx);
        #[cfg(not(target_arch = "wasm32"))]
        let (host, port) = (self.host.clone(), self.port);
        #[cfg(target_arch = "wasm32")]
        {
            wasm_bindgen_futures::spawn_local(async move {
                let path = format!("/api/groups/{}?events=200", id);
                let detail = match crate::transport::fetch_json(&path).await {
                    Ok(v) => Ok(GroupDetail::from_json(&v)),
                    Err(e) => Err(e),
                };
                let _ = tx.send(GroupMsg {
                    detail,
                    action: false,
                });
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(move || {
            let detail = fetch_detail(&host, port, &id);
            let _ = tx.send(GroupMsg {
                detail,
                action: false,
            });
        });
    }

    /// Drain live drafts and both request channels, then schedule the next
    /// detail fetch. Polling is independent of actions so a slow send cannot
    /// freeze the room.
    pub fn poll(&mut self, clock: f64) -> bool {
        if let Some(rx) = self.trash_inbox.take() {
            match rx.try_recv() {
                Ok(Ok(())) => {
                    self.trash_busy = false;
                    self.close();
                    return true;
                }
                Ok(Err(error)) => {
                    self.trash_busy = false;
                    self.action_error = Some(error);
                    return true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.trash_inbox = Some(rx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.trash_busy = false;
                    self.action_error = Some("Could not move the project to Trash.".to_string());
                }
            }
        }
        let mut changed = self.poll_live();
        if let Some(rx) = self.poll_inbox.take() {
            match rx.try_recv() {
                Ok(msg) => changed |= self.apply_group_msg(msg, clock),
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.poll_inbox = Some(rx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.loading = false;
                    changed = true;
                }
            }
        }
        if let Some(rx) = self.inbox.take() {
            match rx.try_recv() {
                Ok(msg) => changed |= self.apply_group_msg(msg, clock),
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.inbox = Some(rx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.loading = false;
                    changed = true;
                }
            }
        }
        if self.open_id.is_some()
            && clock - self.last_ok >= 1.0
            && clock - self.last_try >= 1.0
            && !self.loading
            && self.poll_inbox.is_none()
        {
            let id = self.open_id.clone().unwrap_or_default();
            self.spawn_detail(id, false);
        }
        // Keep the canonical group transcript current with detail, filter,
        // pending send and live drafts (rebuilds only on fingerprint change).
        changed |= bridge::sync(self);
        changed
    }

    fn apply_group_msg(&mut self, msg: GroupMsg, clock: f64) -> bool {
        let action = msg.action;
        let finished_op = if action { self.op_busy.take() } else { None };
        let was_sending = action && self.sending;
        self.loading = false;
        if action {
            self.sending = false;
            self.busy_item = None;
        }
        match msg.detail {
            Ok(detail) => {
                let pending_landed = was_sending
                    && self.pending_send.as_ref().is_some_and(|pending| {
                        detail.messages.iter().any(|message| {
                            message.from.eq_ignore_ascii_case("owner")
                                && message.body == pending.body
                                && message.seq > 0
                        })
                    });
                if pending_landed {
                    self.pending_send = None;
                }
                self.detail = Some(detail);
                self.sync_live_streams();
                if self.pending_settings {
                    self.pending_settings = false;
                    crate::group::settings::open(self);
                }
                self.error = None;
                self.action_error = None;
                self.last_ok = clock;
                if let Some(op) = finished_op {
                    let label = match op.as_str() {
                        "approve_plan" => "Plan approved — starting the team.".to_string(),
                        "start" => "Team started.".to_string(),
                        "resume" => "Team resumed.".to_string(),
                        "pause" => "Pause requested — current work may finish.".to_string(),
                        "stop" => "Stop requested.".to_string(),
                        "close" => "Project closed.".to_string(),
                        other => format!("{other} requested."),
                    };
                    self.queued = Some(label);
                }
            }
            Err(error) => {
                if was_sending {
                    self.send_error = Some(error);
                    if let Some(pending) = self.pending_send.take() {
                        self.draft.text = pending.body;
                    }
                } else if action && self.detail.is_some() {
                    self.action_error = Some(error);
                } else {
                    self.error = Some(error);
                }
            }
        }
        true
    }

    /// True while a live draft is still growing. The shell wakes faster so
    /// token text lands on screen instead of waiting for the 1 s poll.
    pub fn live_animating(&self) -> bool {
        let now = crate::clock::now_millis() as f64;
        self.live.values().any(|live| {
            !live.finished
                && now - live.updated_at_ms < 600.0
                && (!live.text.is_empty() || !live.reasoning.is_empty())
        })
    }

    fn sync_live_streams(&mut self) {
        let (active, active_chats, final_runs) = {
            let Some(detail) = self.detail.as_ref() else {
                return;
            };
            let active: Vec<(String, String, String, f64)> = detail
                .typing_runs()
                .into_iter()
                .filter_map(|run| {
                    let chat_id = run.chat_id.clone()?;
                    let label = if matches!(run.kind.as_str(), "supervisor" | "standup") {
                        "Orchestrator".to_string()
                    } else {
                        run.member
                            .clone()
                            .or_else(|| run.agent_key.clone())
                            .unwrap_or_else(|| "Member".to_string())
                    };
                    let run_id = run.run_id.clone().unwrap_or_else(|| run.id.clone());
                    Some((chat_id, run_id, label, run.started_at.unwrap_or(0.0)))
                })
                .collect();
            let active_chats: std::collections::HashSet<String> =
                active.iter().map(|(chat_id, ..)| chat_id.clone()).collect();
            let final_runs: std::collections::HashSet<String> = detail
                .messages
                .iter()
                .filter_map(|message| message.run_id.clone())
                .collect();
            (active, active_chats, final_runs)
        };
        #[cfg(target_arch = "wasm32")]
        let _ = active;
        self.live.retain(|chat_id, live| {
            if !active_chats.contains(chat_id) {
                return false;
            }
            !(live.finished && final_runs.contains(&live.run_id))
        });
        self.live_threads
            .retain(|chat_id| active_chats.contains(chat_id));
        #[cfg(not(target_arch = "wasm32"))]
        {
            for (chat_id, run_id, label, started_at) in active {
                if self.live_threads.contains(&chat_id) {
                    continue;
                }
                self.spawn_live_stream(chat_id.clone(), run_id.clone(), label.clone(), started_at);
                self.live_threads.insert(chat_id.clone());
                self.live.entry(chat_id.clone()).or_insert(GroupLive {
                    chat_id,
                    run_id,
                    label,
                    started_at,
                    ..GroupLive::default()
                });
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn spawn_live_stream(
        &mut self,
        chat_id: String,
        run_id: String,
        label: String,
        started_at: f64,
    ) {
        if self.live_tx.is_none() {
            let (tx, rx) = std::sync::mpsc::channel();
            self.live_tx = Some(tx);
            self.live_inbox = Some(rx);
        }
        let Some(tx) = self.live_tx.clone() else {
            return;
        };
        let host = self.host.clone();
        let port = self.port;
        std::thread::spawn(move || {
            let path = format!("/api/chats/{chat_id}/events");
            let mut on_frame = |frame: crate::stream::SseFrame| -> bool {
                if frame.event == "server.connected" {
                    return true;
                }
                let terminal = frame.event == "done" || frame.event == "error";
                let sent = tx
                    .send(GroupLiveMsg {
                        chat_id: chat_id.clone(),
                        run_id: run_id.clone(),
                        label: label.clone(),
                        started_at,
                        frame,
                    })
                    .is_ok();
                sent && !terminal
            };
            let _ = crate::transport::get_sse(&host, port, &path, &mut on_frame);
            let _ = tx.send(GroupLiveMsg {
                chat_id,
                run_id,
                label,
                started_at,
                frame: crate::stream::SseFrame::new("closed", serde_json::json!({})),
            });
        });
    }

    fn poll_live(&mut self) -> bool {
        let Some(rx) = self.live_inbox.take() else {
            return false;
        };
        let mut changed = false;
        loop {
            match rx.try_recv() {
                Ok(msg) => changed |= self.apply_live_frame(msg),
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.live_inbox = Some(rx);
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    break;
                }
            }
        }
        changed
    }

    fn apply_live_frame(&mut self, msg: GroupLiveMsg) -> bool {
        let entry = self
            .live
            .entry(msg.chat_id.clone())
            .or_insert_with(|| GroupLive {
                chat_id: msg.chat_id.clone(),
                run_id: msg.run_id.clone(),
                label: msg.label.clone(),
                started_at: msg.started_at,
                ..GroupLive::default()
            });
        entry.updated_at_ms = crate::clock::now_millis() as f64;
        let frame = msg.frame;
        match frame.event.as_str() {
            "delta" => {
                let kind = frame
                    .data
                    .get("kind")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let text = frame
                    .data
                    .get("text")
                    .or_else(|| frame.data.get("preview"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                match kind {
                    "text" | "text_snapshot" => {
                        if !text.is_empty() {
                            entry.text.push_str(text);
                            cap_live_text(&mut entry.text);
                        }
                    }
                    "reasoning" | "reasoning_snapshot" => {
                        if !text.is_empty() {
                            entry.reasoning.push_str(text);
                            cap_live_text(&mut entry.reasoning);
                        }
                    }
                    "tool_started" => {
                        if let Some(tool) =
                            frame.data.get("tool").and_then(serde_json::Value::as_str)
                        {
                            entry.activity = format!("Using {tool}");
                        }
                    }
                    "tool_finished" => {
                        entry.activity.clear();
                    }
                    "reset" => {
                        entry.text.clear();
                        entry.reasoning.clear();
                        entry.activity.clear();
                    }
                    // Status frames (turn timing, token meters) are internal
                    // bookkeeping. Only tool activity is useful in the room.
                    _ => {}
                }
                true
            }
            "session.text.delta" => {
                if let Some(text) = frame.data.get("delta").and_then(serde_json::Value::as_str) {
                    if !text.is_empty() {
                        entry.text.push_str(text);
                        cap_live_text(&mut entry.text);
                    }
                }
                true
            }
            "session.reasoning.delta" => {
                if let Some(text) = frame.data.get("delta").and_then(serde_json::Value::as_str) {
                    if !text.is_empty() {
                        entry.reasoning.push_str(text);
                        cap_live_text(&mut entry.reasoning);
                    }
                }
                true
            }
            "session.text.ended" => {
                if entry.text.is_empty() {
                    if let Some(text) = frame.data.get("text").and_then(serde_json::Value::as_str) {
                        entry.text.push_str(text);
                    }
                }
                true
            }
            "session.reasoning.ended" => {
                if entry.reasoning.is_empty() {
                    if let Some(text) = frame.data.get("text").and_then(serde_json::Value::as_str) {
                        entry.reasoning.push_str(text);
                    }
                }
                true
            }
            "session.tool.input.started" => {
                if let Some(tool) = frame.data.get("name").and_then(serde_json::Value::as_str) {
                    entry.activity = format!("Using {tool}");
                }
                true
            }
            "session.tool.success" | "session.tool.failed" => {
                entry.activity.clear();
                true
            }
            "done" | "error" | "closed" => {
                entry.finished = true;
                true
            }
            _ => false,
        }
    }

    pub fn start_team(&mut self) {
        let Some(detail) = self.detail.as_ref() else {
            return;
        };
        if matches!(
            detail.project.status.as_str(),
            "plan_ready" | "paused" | "scheduled"
        ) {
            // The start op accepts a parked plan and a paused/scheduled run.
            // The banner keeps the explicit plan-approval path.
            self.op("start");
        }
    }

    pub fn resolve(&mut self, item: &GroupItem, grant: bool) {
        let Some(id) = self.open_id.clone() else {
            return;
        };
        self.busy_item = Some(item.id.clone());
        self.action_error = None;
        self.queued = None;
        #[cfg(not(target_arch = "wasm32"))]
        let (host, port) = (self.host.clone(), self.port);
        let item_id = item.id.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.inbox = Some(rx);
        let body = serde_json::json!({ "grant": grant, "note": "" });
        let path = format!("/api/groups/{id}/items/{item_id}/approval");
        let id_for_fetch = id.clone();
        #[cfg(target_arch = "wasm32")]
        {
            wasm_bindgen_futures::spawn_local(async move {
                let result = match crate::transport::fetch_send("POST", &path, Some(&body)).await {
                    Ok(_) => fetch_detail_wasm(&id_for_fetch).await,
                    Err(e) => Err(e),
                };
                let _ = tx.send(GroupMsg {
                    detail: result,
                    action: true,
                });
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(move || {
            let result = crate::transport::send_json(&host, port, "POST", &path, &body)
                .map(|_| ())
                .and_then(|()| fetch_detail(&host, port, &id_for_fetch));
            let _ = tx.send(GroupMsg {
                detail: result,
                action: true,
            });
        });
    }

    pub fn op(&mut self, op: &str) {
        self.op_with(op, serde_json::json!({}));
    }

    pub fn op_with(&mut self, op: &str, params: serde_json::Value) {
        let Some(id) = self.open_id.clone() else {
            return;
        };
        self.op_busy = Some(op.to_string());
        self.action_error = None;
        self.queued = None;
        #[cfg(not(target_arch = "wasm32"))]
        let (host, port) = (self.host.clone(), self.port);
        let body = serde_json::json!({ "op": op, "params": params });
        let path = format!("/api/groups/{id}/update");
        let id_for_fetch = id.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.inbox = Some(rx);
        #[cfg(target_arch = "wasm32")]
        {
            wasm_bindgen_futures::spawn_local(async move {
                let result = match crate::transport::fetch_send("POST", &path, Some(&body)).await {
                    Ok(_) => fetch_detail_wasm(&id_for_fetch).await,
                    Err(e) => Err(e),
                };
                let _ = tx.send(GroupMsg {
                    detail: result,
                    action: true,
                });
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(move || {
            let result = crate::transport::send_json(&host, port, "POST", &path, &body)
                .map(|_| ())
                .and_then(|()| fetch_detail(&host, port, &id_for_fetch));
            let _ = tx.send(GroupMsg {
                detail: result,
                action: true,
            });
        });
    }

    pub fn send(&mut self) {
        let Some(id) = self.open_id.clone() else {
            return;
        };
        let body = self.draft.text.trim().to_string();
        if body.is_empty() || self.sending {
            return;
        }
        self.sending = true;
        self.send_error = None;
        self.action_error = None;
        self.queued = None;
        self.menu = Menu::None;
        self.draft.text.clear();
        let targets = self.targets.clone();
        let reply_to = self.reply_to;
        let pending_to = if targets.iter().any(|target| target == "all") {
            "all".to_string()
        } else if targets.len() == 1 {
            targets[0].clone()
        } else {
            targets.join(", ")
        };
        self.pending_send = Some(GroupMessage {
            seq: 0,
            ts: (crate::clock::now_millis() as f64 / 1000.0) as i64,
            from: "owner".to_string(),
            to: pending_to,
            to_labels: targets.clone(),
            body: body.clone(),
            kind: "note".to_string(),
            intent: "ask".to_string(),
            item_id: None,
            run_id: None,
            from_member_id: None,
            reply_to: reply_to.map(|seq| seq as u64),
            thread_root: None,
            reply_all: false,
            deliver: true,
        });
        self.reply_to = None;
        self.reply_preview = None;
        #[cfg(not(target_arch = "wasm32"))]
        let (host, port) = (self.host.clone(), self.port);
        let payload = serde_json::json!({
            "body": body,
            "content": body,
            "to": targets.clone(),
            "target": targets,
            "from": "owner",
            "kind": "note",
            "intent": "ask",
            "reply_to": reply_to,
        });
        let path = format!("/api/groups/{id}/messages");
        let fallback = format!("/api/groups/{id}/update");
        let id_for_fetch = id.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.inbox = Some(rx);
        #[cfg(target_arch = "wasm32")]
        {
            wasm_bindgen_futures::spawn_local(async move {
                let result = match crate::transport::fetch_send("POST", &path, Some(&payload)).await
                {
                    Ok(_) => fetch_detail_wasm(&id_for_fetch).await,
                    Err(_) => {
                        let fallback_body =
                            serde_json::json!({ "op": "message", "params": payload });
                        match crate::transport::fetch_send("POST", &fallback, Some(&fallback_body))
                            .await
                        {
                            Ok(_) => fetch_detail_wasm(&id_for_fetch).await,
                            Err(e) => Err(e),
                        }
                    }
                };
                let _ = tx.send(GroupMsg {
                    detail: result,
                    action: true,
                });
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(move || {
            let posted = crate::transport::send_json(&host, port, "POST", &path, &payload);
            let result = match posted {
                Ok(_) => fetch_detail(&host, port, &id_for_fetch),
                Err(_) => {
                    let fallback_body = serde_json::json!({ "op": "message", "params": payload });
                    crate::transport::send_json(&host, port, "POST", &fallback, &fallback_body)
                        .map(|_| ())
                        .and_then(|()| fetch_detail(&host, port, &id_for_fetch))
                }
            };
            let _ = tx.send(GroupMsg {
                detail: result,
                action: true,
            });
        });
    }

    pub fn stop(&mut self) {
        self.op("stop");
    }

    pub fn approve_plan(&mut self) {
        let Some(id) = self.open_id.clone() else {
            return;
        };
        self.op_busy = Some("approve_plan".to_string());
        self.action_error = None;
        self.queued = None;
        let (tx, rx) = std::sync::mpsc::channel();
        self.inbox = Some(rx);
        #[cfg(not(target_arch = "wasm32"))]
        let (host, port) = (self.host.clone(), self.port);
        let path = format!("/api/groups/{id}/approve-plan");
        #[cfg(target_arch = "wasm32")]
        {
            wasm_bindgen_futures::spawn_local(async move {
                let result =
                    match crate::transport::fetch_send("POST", &path, Some(&serde_json::json!({})))
                        .await
                    {
                        Ok(_) => fetch_detail_wasm(&id).await,
                        Err(e) => Err(e),
                    };
                let _ = tx.send(GroupMsg {
                    detail: result,
                    action: true,
                });
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(move || {
            let result =
                crate::transport::send_json(&host, port, "POST", &path, &serde_json::json!({}))
                    .map(|_| ())
                    .and_then(|()| fetch_detail(&host, port, &id));
            let _ = tx.send(GroupMsg {
                detail: result,
                action: true,
            });
        });
    }

    pub fn trash_project(&mut self) {
        let Some(id) = self.open_id.clone() else {
            return;
        };
        if self.trash_busy {
            return;
        }
        self.trash_busy = true;
        self.action_error = None;
        let (tx, rx) = std::sync::mpsc::channel();
        self.trash_inbox = Some(rx);
        #[cfg(not(target_arch = "wasm32"))]
        let (host, port) = (self.host.clone(), self.port);
        let path = format!("/api/groups/{id}");
        #[cfg(target_arch = "wasm32")]
        {
            wasm_bindgen_futures::spawn_local(async move {
                let result = match crate::transport::fetch_send("DELETE", &path, None).await {
                    Ok(_) => Ok(()),
                    Err(e) => Err(e),
                };
                let _ = tx.send(result);
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(move || {
            let result =
                crate::transport::send_json(&host, port, "DELETE", &path, &serde_json::json!({}))
                    .map(|_| ());
            let _ = tx.send(result);
        });
    }

    pub fn set_path_note(&mut self, note: String) {
        self.path_note = Some(note);
    }
}

fn cap_live_text(text: &mut String) {
    const LIMIT: usize = 12_000;
    if text.chars().count() <= LIMIT {
        return;
    }
    let skip = text.chars().count().saturating_sub(LIMIT);
    *text = text.chars().skip(skip).collect();
}

#[cfg(not(target_arch = "wasm32"))]
fn fetch_detail(host: &str, port: u16, id: &str) -> Result<GroupDetail, String> {
    let path = format!("/api/groups/{id}?events=200");
    crate::transport::get_json(host, port, &path).map(|v| GroupDetail::from_json(&v))
}

#[cfg(target_arch = "wasm32")]
async fn fetch_detail_wasm(id: &str) -> Result<GroupDetail, String> {
    let path = format!("/api/groups/{id}?events=200");
    match crate::transport::fetch_json(&path).await {
        Ok(v) => Ok(GroupDetail::from_json(&v)),
        Err(e) => Err(e),
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::channel;
    use std::time::{Duration, Instant};

    fn read_request(sock: &mut std::net::TcpStream) -> String {
        let mut raw = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = sock.read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&raw);
            if let Some(end) = text.find("\r\n\r\n") {
                let len = text[..end]
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("Content-Length: ")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if raw.len() >= end + 4 + len {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&raw).to_string()
    }

    #[test]
    fn composer_sends_multi_targets_and_reply_thread() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = channel::<String>();
        std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept() else {
                    break;
                };
                let request = read_request(&mut sock);
                if request.starts_with("POST /api/groups/p1/messages ") {
                    let body = request
                        .split_once("\r\n\r\n")
                        .map(|(_, body)| body.to_string())
                        .unwrap_or_default();
                    let _ = tx.send(body);
                    let _ = sock.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 19\r\nConnection: close\r\n\r\n{\"ok\":true,\"seq\":7}",
                    );
                } else {
                    let detail = serde_json::json!({
                        "id": "p1", "path": "C:/meta", "workspace_path": "C:/work",
                        "current_cycle": 1,
                        "project": {"id": "p1", "title": "Chat", "goal": "Talk", "status": "running", "cycle": 1},
                        "members": [
                            {"id": "m1", "display": "Developer 1", "agent_key": "developer", "typing": true,
                             "active_run": {"id": "r1", "kind": "chat", "chat_id": "c1"}},
                            {"id": "m2", "display": "UI 1", "agent_key": "ui"}
                        ],
                        "messages": [
                            {"seq": 7, "ts": 10, "from": "owner", "to": "Developer 1, UI 1",
                             "to_labels": ["Developer 1", "UI 1"], "body": "ping", "kind": "note",
                             "intent": "ask", "reply_to": 5, "thread_root": 5}
                        ],
                        "milestones": [], "items": [], "events": [], "runs": []
                    })
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        detail.len(),
                        detail
                    );
                    let _ = sock.write_all(response.as_bytes());
                }
            }
        });

        let mut g = GroupState {
            host: "127.0.0.1".to_string(),
            port,
            open_id: Some("p1".to_string()),
            targets: vec!["Developer 1".to_string(), "UI 1".to_string()],
            reply_to: Some(5),
            reply_preview: Some(("Developer 1".to_string(), "earlier".to_string())),
            ..GroupState::default()
        };
        g.draft.text = "ping".to_string();
        g.send();
        assert!(g.reply_to.is_none(), "reply target clears after send");
        assert_eq!(
            g.pending_send.as_ref().map(|message| message.body.as_str()),
            Some("ping"),
            "the owner message is painted optimistically"
        );

        let started = Instant::now();
        while g.detail.is_none() && started.elapsed() < Duration::from_secs(5) {
            g.poll(started.elapsed().as_secs_f64());
            std::thread::sleep(Duration::from_millis(10));
        }
        let body = rx.recv_timeout(Duration::from_secs(2)).expect("POST body");
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["to"], serde_json::json!(["Developer 1", "UI 1"]));
        assert_eq!(value["reply_to"], 5);
        assert_eq!(value["intent"], "ask");
        let detail = g.detail.expect("detail refreshed");
        assert_eq!(detail.messages[0].reply_to, Some(5));
        assert_eq!(detail.messages[0].to_labels.len(), 2);
        assert_eq!(detail.typing().len(), 1);
        assert!(
            g.pending_send.is_none(),
            "server detail replaces the optimistic row"
        );
    }

    #[test]
    fn second_detail_snapshot_updates_the_chat_without_reopening() {
        let detail = |seq: u64, body: &str| {
            GroupDetail::from_json(&serde_json::json!({
                "id": "p1",
                "project": {"id": "p1", "title": "Chat", "status": "running"},
                "messages": [{
                    "seq": seq, "ts": seq, "from": "Orchestrator", "to": "owner",
                    "body": body, "kind": "reply", "intent": "ask"
                }]
            }))
        };
        let mut g = GroupState {
            open_id: Some("p1".to_string()),
            ..GroupState::default()
        };
        assert!(g.apply_group_msg(
            GroupMsg {
                detail: Ok(detail(1, "first")),
                action: false,
            },
            1.0
        ));
        assert_eq!(g.detail.as_ref().unwrap().messages.len(), 1);
        assert!(g.apply_group_msg(
            GroupMsg {
                detail: Ok(detail(2, "second")),
                action: false,
            },
            2.0
        ));
        let messages = &g.detail.as_ref().unwrap().messages;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].body, "second");
    }

    #[test]
    fn canonical_live_frames_accumulate_and_finish() {
        let mut g = GroupState::default();
        let frame = |event: &str, data: serde_json::Value| GroupLiveMsg {
            chat_id: "chat-live".to_string(),
            run_id: "run-live".to_string(),
            label: "Developer".to_string(),
            started_at: 1.0,
            frame: crate::stream::SseFrame::new(event, data),
        };
        assert!(g.apply_live_frame(frame(
            "session.reasoning.delta",
            serde_json::json!({"delta": "Think."})
        )));
        assert!(g.apply_live_frame(frame(
            "session.text.delta",
            serde_json::json!({"delta": "Working"})
        )));
        assert!(g.apply_live_frame(frame(
            "session.tool.input.started",
            serde_json::json!({"name": "read"})
        )));
        assert!(g.apply_live_frame(frame(
            "session.tool.success",
            serde_json::json!({"id": "c1"})
        )));
        assert!(g.apply_live_frame(frame(
            "session.text.delta",
            serde_json::json!({"delta": " now."})
        )));
        let live = g.live.get("chat-live").expect("live draft");
        assert_eq!(live.reasoning, "Think.");
        assert_eq!(live.text, "Working now.");
        assert!(live.activity.is_empty());
        assert!(g.live_animating());
        assert!(g.apply_live_frame(frame("done", serde_json::json!({}))));
        assert!(!g.live_animating());
        assert!(g.live["chat-live"].finished);
    }

    #[test]
    fn live_draft_frames_accumulate_and_finish() {
        let mut g = GroupState::default();
        let frame = |event: &str, kind: &str, text: &str| GroupLiveMsg {
            chat_id: "chat-live".to_string(),
            run_id: "run-live".to_string(),
            label: "Developer".to_string(),
            started_at: 1.0,
            frame: crate::stream::SseFrame::new(
                event,
                serde_json::json!({"kind": kind, "text": text}),
            ),
        };
        assert!(g.apply_live_frame(frame("delta", "reasoning", "Think.")));
        assert!(g.apply_live_frame(frame("delta", "text", "Working")));
        assert!(g.apply_live_frame(frame("delta", "text", " now.")));
        let live = g.live.get("chat-live").expect("live draft");
        assert_eq!(live.reasoning, "Think.");
        assert_eq!(live.text, "Working now.");
        assert!(g.live_animating());
        assert!(g.apply_live_frame(frame("done", "", "")));
        assert!(!g.live_animating());
        assert!(g.live["chat-live"].finished);
    }
}
