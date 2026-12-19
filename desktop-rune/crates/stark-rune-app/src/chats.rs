//! Real chat data for the Rune shell.
//!
//! Ports the boot half of `hooks/useSessions.ts` (open tabs + every chat
//! summary) and the tidy-tree layout of `canvas/Graph.ts` so the map shows
//! The same cards the reference UI does, at the same coordinates.
//!
//! Contract:
//! - `GET /api/ui/state` → `{open_tabs:["ws:chat"], active_tab}`
//! - `GET /api/workspaces` → `{workspaces:[{id,name,chatCount,…}]}`
//! - `GET /api/workspaces/{id}/chats` → `{chats:[…]}` (per workspace)
//! - `GET /api/workspaces/{id}/chats/{chat}` → `{messages:[…]}` (open tabs)
//!
//! Everything is read-only. Failures fall back to the seeded scene so the
//! shell always renders.

use std::collections::HashMap;

/// Global parent lookup across every workspace (the reference UI `buildGlobalLookup`):
/// chat id → (title, workspace name), first workspace wins. Powers the
/// coding groups' `from X` badges for cross-workspace spawned children.
pub fn parent_lookup(chats: &[ChatSummary]) -> HashMap<String, (String, String)> {
    let mut map = HashMap::new();
    for chat in chats {
        map.entry(chat.id.clone()).or_insert_with(|| {
            let title = display_title(&chat.title);
            (title, chat.workspace_name.clone())
        });
    }
    map
}

/// Display title (`cleanChatTitle`): strip stacked ` · Agent` suffixes.
pub fn display_title(title: &str) -> String {
    let mut out = title.trim().to_string();
    if out.is_empty() {
        return "Untitled".to_string();
    }
    loop {
        let lower = out.to_ascii_lowercase();
        let mut stripped = false;
        for suffix in [" · general", " · dev", " · ui", " · devops"] {
            if lower.ends_with(suffix) {
                out.truncate(out.len() - suffix.len());
                out = out.trim().to_string();
                stripped = true;
                break;
            }
        }
        if !stripped {
            break;
        }
    }
    if out.is_empty() {
        title.trim().to_string()
    } else {
        out
    }
}

/// Sidebar stamp (`HouseSidebar.relativeTime`): `now`, `23m`, `5h`, `9d`.
/// No `ago` suffix and no seconds tier — the compact list format.
pub fn relative_time_short(value: &str) -> String {
    if value.trim().is_empty() {
        return String::new();
    }
    let Some(then) = crate::agents::parse_timestamp(value) else {
        return String::new();
    };
    let now = (crate::notes::now_millis() / 1000) as i64;
    let mins = (now - then).max(0) / 60;
    if mins < 1 {
        "now".to_string()
    } else if mins < 60 {
        format!("{mins}m")
    } else {
        let hrs = mins / 60;
        if hrs < 24 {
            format!("{hrs}h")
        } else {
            format!("{}d", hrs / 24)
        }
    }
}

/// Canonical id of the harness project (Main). The server registers the
/// harness root as a real workspace with this id; every non-project chat
/// lives there.
pub const HARNESS_WORKSPACE_ID: &str = "ws-harness";

/// Maps a legacy virtual workspace id onto its canonical project id
/// (`_general`/`_personal`/`_house` → Main, `_dfd` → the DFD folder
/// project). Unknown ids pass through. Used only at boundaries: persisted
/// snapshot keys/filters written by older clients.
pub fn canonical_workspace_id(id: &str) -> String {
    match id.trim() {
        "_general" | "_personal" | "_house" | "" => HARNESS_WORKSPACE_ID.to_string(),
        "_dfd" => "ws-dfd".to_string(),
        other => other.to_string(),
    }
}

/// Rewrites the workspace prefix of a `workspace:chat` key to its canonical
/// id (persisted tabs/pins from older clients).
pub fn canonical_chat_key(key: &str) -> String {
    match key.split_once(':') {
        Some((ws, chat)) => format!("{}:{chat}", canonical_workspace_id(ws)),
        None => key.to_string(),
    }
}

/// One workspace in `GET /api/workspaces` (the reference UI `WorkspaceInfo`). Kept
/// alongside the chats so the session layer can map an active run's
/// `workspace_path` back to its workspace id and pick the workspace behind
/// each sidebar filter (Coding → projects, General → personal, …).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChatWorkspace {
    pub id: String,
    pub name: String,
    /// The harness project (Main): the server's `isHarness` flag, or the
    /// canonical id for locally built records.
    pub harness: bool,
    pub path: String,
    pub chat_count: i64,
    pub exists: bool,
}

impl ChatWorkspace {
    pub fn is_harness(&self) -> bool {
        self.harness || self.id == HARNESS_WORKSPACE_ID
    }

    /// Real project folders (including the DFD folder project). The Coding
    /// sidebar filter lists these grouped by workspace.
    pub fn is_project(&self) -> bool {
        !self.is_harness()
    }
}

/// One chat page in `GET /api/workspaces/{id}/chats`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChatSummary {
    pub id: String,
    pub workspace_id: String,
    pub workspace_name: String,
    pub title: String,
    pub updated_at: String,
    pub created_at: String,
    pub message_count: i64,
    pub parent_chat_id: Option<String>,
    pub parent_workspace_id: Option<String>,
    pub last_message: String,
    pub last_role: String,
}

impl ChatSummary {
    /// Stable page key (`workspaceId:chatId`, the reference UI `chatKey`).
    pub fn key(&self) -> String {
        format!("{}:{}", self.workspace_id, self.id)
    }

    /// Canvas card id (`chat:workspaceId:chatId`, the reference UI `itemId`).
    pub fn card_id(&self) -> String {
        format!("chat:{}", self.key())
    }

    /// Actor label shown as the card subtitle (`resolveChatActor`).
    pub fn actor(&self) -> &'static str {
        let title = self.title.to_ascii_lowercase();
        if title.ends_with("· general") {
            return "General";
        }
        for role in ["dev", "ui", "devops"] {
            if title.ends_with(&format!("· {role}")) {
                return "Developer";
            }
        }
        if canonical_workspace_id(&self.workspace_id) == HARNESS_WORKSPACE_ID {
            "Orchestrator"
        } else {
            "Developer"
        }
    }
}

/// One uploaded (or restored) file (`ChatAttachment` in `types/index.ts`).
/// `id` is the server's stored filename; a local draft file has no id until
/// The composer uploads it. `path` is the on-disk path the backend returns,
/// which is what the native image cache decodes.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChatAttachment {
    pub id: String,
    pub name: String,
    /// MIME type (`file.type` in the reference UI).
    pub file_type: String,
    pub size: u64,
    pub path: String,
    pub is_image: bool,
    pub url: Option<String>,
}

impl ChatAttachment {
    /// Parse one `metadata.attachments` entry; unknown fields are ignored,
    /// exactly like the reference UI reading the typed object.
    pub fn from_json(v: &serde_json::Value) -> Self {
        Self {
            id: str_of(v, "id"),
            name: str_of(v, "name"),
            file_type: str_of(v, "type"),
            size: u64_of(v, "size"),
            path: str_of(v, "path"),
            is_image: v
                .get("isImage")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            url: opt_str_of(v, "url"),
        }
    }

    /// Wire shape sent inside the user message metadata and the chat run
    /// (`RunRequest.attachments`). Field order follows the reference UI object.
    pub fn to_json(&self) -> serde_json::Value {
        let mut value = serde_json::json!({
            "id": self.id,
            "name": self.name,
            "type": self.file_type,
            "size": self.size,
            "path": self.path,
            "isImage": self.is_image,
        });
        if let Some(url) = &self.url {
            value["url"] = serde_json::Value::String(url.clone());
        }
        value
    }
}

/// Browser `File.type` stand-in for a picked path; the backend stores this
/// MIME with the upload and the reference UI's card kind reads from it.
pub fn mime_for_path(path: &std::path::Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "ogg" | "oga" => "audio/ogg",
        "webm" => "audio/webm",
        "flac" => "audio/flac",
        "pdf" => "application/pdf",
        "txt" | "md" | "log" => "text/plain; charset=utf-8",
        "json" => "application/json",
        "csv" => "text/csv; charset=utf-8",
        "mp4" => "video/mp4",
        _ => "application/octet-stream",
    }
}

/// File status inside `metadata.artifacts` (`MessageBubble.ArtifactFile`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ArtifactStatus {
    Added,
    #[default]
    Modified,
    Deleted,
}

/// One file inside `metadata.artifacts` (`MessageBubble.ArtifactFile`):
/// structured `files` entries win, else the legacy `files_created` /
/// `files_modified` / `files_deleted` path lists (zero stats, no diffs).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ArtifactFile {
    pub path: String,
    pub status: ArtifactStatus,
    pub additions: u64,
    pub deletions: u64,
    /// Unified diff for the Review modal (`DiffView diff={file.diff}`).
    pub diff: String,
}

/// Run file summary inside `metadata.artifacts`
/// (`MessageBubble.ArtifactSummary`): header counts, per-file stats, the
/// undo run id and the tests flag.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RunArtifacts {
    pub run_id: String,
    pub files: Vec<ArtifactFile>,
    /// Explicit totals; `None` falls back to the per-file sum (the reference UI's `??`).
    pub total_additions: Option<u64>,
    pub total_deletions: Option<u64>,
    pub tests_passing: bool,
}

impl RunArtifacts {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn additions(&self) -> u64 {
        self.total_additions
            .unwrap_or_else(|| self.files.iter().map(|f| f.additions).sum())
    }

    pub fn deletions(&self) -> u64 {
        self.total_deletions
            .unwrap_or_else(|| self.files.iter().map(|f| f.deletions).sum())
    }

    /// Parse `metadata.artifacts`; `None` when no files are listed (the reference UI
    /// renders nothing then).
    pub fn from_json(v: &serde_json::Value) -> Option<Self> {
        let status_of = |s: &str| match s {
            "added" | "created" => ArtifactStatus::Added,
            "deleted" | "removed" => ArtifactStatus::Deleted,
            _ => ArtifactStatus::Modified,
        };
        let u64_of = |f: &serde_json::Map<String, serde_json::Value>, k: &str| {
            f.get(k).and_then(|x| x.as_u64()).unwrap_or(0)
        };
        let mut files = Vec::new();
        if let Some(list) = v.get("files").and_then(|x| x.as_array()) {
            for f in list.iter().filter_map(|x| x.as_object()) {
                let path = f
                    .get("path")
                    .and_then(|x| x.as_str())
                    .unwrap_or_default()
                    .to_string();
                if path.is_empty() {
                    continue;
                }
                files.push(ArtifactFile {
                    path,
                    status: f
                        .get("status")
                        .and_then(|x| x.as_str())
                        .map(status_of)
                        .unwrap_or_default(),
                    additions: u64_of(f, "additions"),
                    deletions: u64_of(f, "deletions"),
                    diff: f
                        .get("diff")
                        .and_then(|x| x.as_str())
                        .unwrap_or_default()
                        .to_string(),
                });
            }
        } else {
            // Legacy path lists (`files_created` / `files_modified` /
            // `files_deleted`): zero stats, no diffs.
            for (key, status) in [
                ("files_created", ArtifactStatus::Added),
                ("files_modified", ArtifactStatus::Modified),
                ("files_deleted", ArtifactStatus::Deleted),
            ] {
                if let Some(list) = v.get(key).and_then(|x| x.as_array()) {
                    for path in list.iter().filter_map(|x| x.as_str()) {
                        if path.is_empty() {
                            continue;
                        }
                        files.push(ArtifactFile {
                            path: path.to_string(),
                            status,
                            ..ArtifactFile::default()
                        });
                    }
                }
            }
        }
        if files.is_empty() {
            return None;
        }
        Some(Self {
            run_id: v
                .get("run_id")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string(),
            files,
            total_additions: v.get("total_additions").and_then(|x| x.as_u64()),
            total_deletions: v.get("total_deletions").and_then(|x| x.as_u64()),
            tests_passing: v
                .get("tests_passing")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
        })
    }
}

/// One transcript row from a chat payload.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChatMsgRow {
    pub key: String,
    pub role: String,
    pub body: String,
    /// The server's original `content` (before presentation cleanup).
    pub raw_body: String,
    pub at: String,
    /// `metadata.duration` (`8s`) — trace header label.
    pub duration: String,
    /// `metadata.isTrace` and the run has an activity segment/steps: the reference UI
    /// renders the collapsed "Worked for …" divider above the answer.
    pub show_trace: bool,
    /// Timeline ends in a tool/reasoning segment: the reference UI keeps the flattened
    /// content out of the answer lane (trace-only row).
    pub hide_body: bool,
    /// `metadata.kind`: `"aborted"` or `"compaction"` renders
    /// `SessionEventDivider` instead of a bubble.
    pub event: String,
    /// Compaction token metadata for `SessionEventDivider`.
    pub event_tokens_before: u64,
    pub event_input: u64,
    pub event_output: u64,
    pub event_status: String,
    pub event_summary: String,
    pub event_error_type: String,
    pub event_error_message: String,
    /// `metadata.usage` is present: the reference UI renders the per-message token/time
    /// footer only then.
    pub has_usage: bool,
    /// `metadata.usage.total_input_tokens` / `total_output_tokens`.
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// Live timeline (`metadata.liveTimeline`, or `thinking` fallback).
    pub timeline: Vec<crate::stream_accum::StreamSegment>,
    /// `presentStream(...).activitySegments`.
    pub activity: Vec<crate::stream_accum::StreamSegment>,
    /// `presentStream(...).finalText` (delegation narration stripped).
    pub final_text: String,
    /// Live agent label (`agentName` on legacy payloads).
    pub agent_name: String,
    /// `metadata.stopped`.
    pub stopped: bool,
    /// `metadata.thinking`.
    pub thinking: String,
    /// Legacy `metadata.steps`.
    pub steps: Vec<crate::stream_accum::TraceStep>,
    /// Persisted retry notice (legacy live snapshots).
    pub retry: Option<crate::stream_accum::RetryNotice>,
    /// Persisted `metadata.liveStatus`.
    pub live_status: Option<crate::stream_accum::RunStatusNotice>,
    /// Per-message usage for the footer/persistence.
    pub run_usage: Option<crate::stream_accum::RunUsage>,
    /// `metadata.artifacts` (`MessageBubble.ArtifactSummary`): file summary
    /// for the run that produced this row. `None` renders no panel.
    pub artifacts: Option<RunArtifacts>,
    /// `metadata.attachments` (`MessageBubble`'s user file cards).
    pub attachments: Vec<ChatAttachment>,
    /// Raw message `metadata` (mentions/secrets/quotes canonical parse
    /// reads), retained verbatim for the canonical transcript bridge.
    pub metadata: serde_json::Value,
}

/// One message ready for `POST …/messages` (assistant completion, partial
/// stop, or inline error). Draining happens on the shell poll thread.
#[derive(Debug, Clone)]
pub struct ChatSave {
    pub workspace_id: String,
    pub chat_id: String,
    pub role: String,
    pub content: String,
    pub metadata: serde_json::Value,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChatSnapshot {
    pub open_tabs: Vec<String>,
    pub active_tab: String,
    /// Persisted pinned session ids (`workspace:chat`), in toggle order.
    pub pinned_chats: Vec<String>,
    /// Persisted sidebar filter (`main` / `coding`); empty when the server
    /// has none. Legacy values normalize in `normalize_filter`.
    pub chats_filter: String,
    /// Every workspace the server reports (paths + flags for run mapping).
    pub workspaces: Vec<ChatWorkspace>,
    /// Open-tab payloads keyed by `workspace:chat` (insertion order = tabs).
    pub messages: HashMap<String, Vec<ChatMsgRow>>,
    pub chats: Vec<ChatSummary>,
}

/// Async result carried from the fetch thread into the UI poll.
pub enum ChatsMsg {
    Snapshot(Result<ChatSnapshot, String>),
    Messages {
        key: String,
        rows: Vec<ChatMsgRow>,
    },
    /// A fire-and-forget mutation failed; the server's list is authoritative
    /// again (`forceRefresh` after an optimistic rename/delete).
    RefreshNeeded,
    /// `/api/runs/active` result for the session running dot.
    ActiveRun(Result<crate::cloud::CloudActive, String>),
    /// Deferred layout write finished. Failures are non-fatal (the reference UI's
    /// `saveUiState` swallows them); the next change retries.
    Saved(Result<(), String>),
}

#[derive(Debug, Default)]
pub struct ChatsState {
    pub inbox: Option<std::sync::mpsc::Receiver<ChatsMsg>>,
    /// Kept so per-chat history fetches share one stream with the snapshot.
    pub tx: Option<std::sync::mpsc::Sender<ChatsMsg>>,
    pub loading: bool,
    pub loaded: bool,
    /// The boot snapshot has been adopted (server layout honoured once).
    /// Later snapshots keep local tabs/pins/filter.
    pub booted: bool,
    pub error: Option<String>,
    /// Latest snapshot (sidebar rows + open tabs).
    pub snapshot: ChatSnapshot,
    /// Boot auto-load is enabled by the real app entry, never by unit tests.
    pub auto: bool,
    pub last_try: f64,
    /// Last 30s sessions poll (`SESSIONS_POLL_MS`).
    pub last_poll: f64,
    /// `/api/runs/active` (2.5s), used for the running dot on rows/tabs.
    pub active_run: Option<crate::cloud::CloudActive>,
    pub last_run_poll: f64,
    pub run_loading: bool,
    /// Last layout payload written to `PUT /api/ui/state` (debounced 400ms).
    pub ui_saved: String,
    pub ui_dirty_at: Option<f64>,
    pub ui_saving: bool,
}

impl ChatsState {
    /// Point the session list at another backend. The old result stream is
    /// closed so a late snapshot from the previous server cannot repopulate
    /// the new one.
    pub fn reset_for_server(&mut self) {
        self.inbox = None;
        self.tx = None;
        self.loading = false;
        self.loaded = false;
        self.booted = false;
        self.error = None;
        self.snapshot = ChatSnapshot::default();
        self.last_try = 0.0;
        self.last_poll = 0.0;
        self.active_run = None;
        self.last_run_poll = 0.0;
        self.run_loading = false;
        self.ui_saved.clear();
        self.ui_dirty_at = None;
        self.ui_saving = false;
    }
}

/// One shared result stream for snapshots and per-chat history.
fn ensure_channel(chats: &mut ChatsState) -> std::sync::mpsc::Sender<ChatsMsg> {
    if chats.tx.is_none() {
        let (tx, rx) = std::sync::mpsc::channel();
        chats.tx = Some(tx);
        chats.inbox = Some(rx);
    }
    chats.tx.clone().expect("channel just ensured")
}

impl Clone for ChatsState {
    fn clone(&self) -> Self {
        Self {
            inbox: None,
            tx: None,
            loading: false,
            loaded: self.loaded,
            booted: self.booted,
            error: self.error.clone(),
            snapshot: self.snapshot.clone(),
            auto: self.auto,
            last_try: self.last_try,
            last_poll: self.last_poll,
            active_run: self.active_run.clone(),
            last_run_poll: self.last_run_poll,
            run_loading: self.run_loading,
            ui_saved: self.ui_saved.clone(),
            ui_dirty_at: self.ui_dirty_at,
            ui_saving: self.ui_saving,
        }
    }
}

fn str_of(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

fn opt_str_of(v: &serde_json::Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

fn u64_of(v: &serde_json::Value, key: &str) -> u64 {
    v.get(key)
        .and_then(|x| x.as_u64().or_else(|| x.as_f64().map(|n| n.max(0.0) as u64)))
        .unwrap_or(0)
}

fn parse_workspace(v: &serde_json::Value) -> (String, String, i64) {
    (
        str_of(v, "id"),
        str_of(v, "name"),
        v.get("chatCount").and_then(|x| x.as_i64()).unwrap_or(0),
    )
}

fn parse_workspace_info(v: &serde_json::Value) -> ChatWorkspace {
    let (id, name, chat_count) = parse_workspace(v);
    let harness = v
        .get("isHarness")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    ChatWorkspace {
        harness: harness || id == HARNESS_WORKSPACE_ID,
        id,
        name,
        path: str_of(v, "path"),
        chat_count,
        exists: v.get("exists").and_then(|x| x.as_bool()).unwrap_or(true),
    }
}

/// Persisted sidebar filters (`ChatsFilter`): `main` (harness project) or
/// `coding` (project folders). Legacy `general`/`personal`/`house` values
/// named rooms that now live in Main and normalize to `main`; unknown
/// values are ignored so a newer client's value never blanks the list.
pub fn normalize_filter(value: &str) -> String {
    match value.trim() {
        "coding" => "coding".to_string(),
        "main" | "general" | "personal" | "house" => "main".to_string(),
        _ => String::new(),
    }
}

fn parse_chat(v: &serde_json::Value, workspace_id: &str, workspace_name: &str) -> ChatSummary {
    ChatSummary {
        id: str_of(v, "id"),
        workspace_id: workspace_id.to_string(),
        workspace_name: workspace_name.to_string(),
        title: str_of(v, "title"),
        updated_at: str_of(v, "updatedAt"),
        created_at: str_of(v, "createdAt"),
        message_count: v.get("messageCount").and_then(|x| x.as_i64()).unwrap_or(0),
        parent_chat_id: opt_str_of(v, "parentChatId"),
        parent_workspace_id: opt_str_of(v, "parentWorkspaceId"),
        last_message: str_of(v, "lastMessage"),
        last_role: str_of(v, "lastRole"),
    }
}

pub(crate) fn parse_messages(v: &serde_json::Value) -> Vec<ChatMsgRow> {
    v.get("messages")
        .and_then(|x| x.as_array())
        .map(|rows| {
            rows.iter()
                .enumerate()
                .map(|(i, m)| {
                    let meta = m.get("metadata");
                    let duration = meta
                        .and_then(|x| x.get("duration"))
                        .and_then(|x| x.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let is_trace = meta
                        .and_then(|x| x.get("isTrace"))
                        .and_then(|x| x.as_bool())
                        .unwrap_or(false);
                    let thinking = meta
                        .and_then(|x| x.get("thinking"))
                        .and_then(|x| x.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let mut timeline = meta
                        .and_then(|x| x.get("liveTimeline"))
                        .map(crate::stream_accum::parse_segments)
                        .unwrap_or_default();
                    // Older projections can carry the flattened reasoning
                    // separately from a timeline that only contains tools or
                    // the final text. Keep the reasoning visible in "Worked
                    // for" whenever the row recorded it.
                    if !thinking.trim().is_empty()
                        && !timeline.iter().any(|segment| {
                            matches!(
                                segment,
                                crate::stream_accum::StreamSegment::Reasoning { .. }
                            )
                        })
                    {
                        timeline.insert(
                            0,
                            crate::stream_accum::StreamSegment::Reasoning {
                                text: thinking.clone(),
                                agent: None,
                                ms: None,
                            },
                        );
                    }
                    let steps = meta
                        .and_then(|x| x.get("steps"))
                        .map(crate::stream_accum::parse_steps)
                        .unwrap_or_default();
                    let role = match str_of(m, "role").as_str() {
                        "assistant" => "agent".to_string(),
                        other => other.to_string(),
                    };
                    let raw_body = str_of(m, "content");
                    // Only agent rows own a timeline; user/error/system text
                    // is rendered as written (MessageBubble never calls
                    // `presentStream` for them).
                    let (final_text, activity, show_trace) = if role == "agent" {
                        let presentation = crate::stream_presentation::present_stream(
                            &timeline, &raw_body, false, &steps,
                        );
                        // A completed agent turn always offers its "Worked for …"
                        // summary when we know how long it ran, even if the run
                        // recorded no timeline (older rows, text-only turns).
                        // The activity body can be empty; the header is still the
                        // way back into whatever the run did record.
                        let show_trace = is_trace
                            || !duration.is_empty()
                            || !presentation.activity.is_empty()
                            || steps.iter().any(|step| step.renderable());
                        (presentation.final_text, presentation.activity, show_trace)
                    } else if role == "user" {
                        (
                            crate::stream_presentation::strip_mailbox_envelope(&raw_body),
                            Vec::new(),
                            false,
                        )
                    } else {
                        (raw_body.clone(), Vec::new(), false)
                    };
                    let hide_body = role == "agent" && final_text.trim().is_empty();
                    let event = meta
                        .and_then(|x| x.get("kind"))
                        .and_then(|x| x.as_str())
                        .filter(|k| *k == "aborted" || *k == "compaction")
                        .unwrap_or_default()
                        .to_string();
                    let has_usage = meta.and_then(|x| x.get("usage")).is_some();
                    let usage = meta.and_then(|x| x.get("usage"));
                    let tokens_in = usage.map(|u| u64_of(u, "total_input_tokens")).unwrap_or(0);
                    let tokens_out = usage.map(|u| u64_of(u, "total_output_tokens")).unwrap_or(0);
                    let retry = meta.and_then(|x| x.get("retry")).and_then(parse_retry);
                    let live_status = meta
                        .and_then(|x| x.get("liveStatus"))
                        .and_then(crate::stream_accum::parse_status);
                    let agent_name = m
                        .get("agentName")
                        .and_then(|x| x.as_str())
                        .or_else(|| {
                            meta.and_then(|x| x.get("agentName"))
                                .and_then(|x| x.as_str())
                        })
                        .unwrap_or_default()
                        .to_string();
                    ChatMsgRow {
                        key: opt_str_of(m, "id").unwrap_or_else(|| format!("msg-{i}")),
                        role,
                        body: final_text.clone(),
                        raw_body,
                        at: str_of(m, "timestamp"),
                        duration,
                        show_trace,
                        hide_body,
                        event,
                        event_tokens_before: meta
                            .and_then(|x| x.get("tokens_before"))
                            .and_then(|x| x.as_u64())
                            .unwrap_or(0),
                        event_input: meta
                            .and_then(|x| x.get("input_tokens"))
                            .and_then(|x| x.as_u64())
                            .unwrap_or(0),
                        event_output: meta
                            .and_then(|x| x.get("output_tokens"))
                            .and_then(|x| x.as_u64())
                            .unwrap_or(0),
                        event_status: meta
                            .and_then(|x| x.get("status"))
                            .and_then(|x| x.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        event_summary: meta
                            .and_then(|x| x.get("summary"))
                            .and_then(|x| x.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        event_error_type: meta
                            .and_then(|x| x.get("error"))
                            .and_then(|x| x.get("type"))
                            .and_then(|x| x.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        event_error_message: meta
                            .and_then(|x| x.get("error"))
                            .and_then(|x| x.get("message"))
                            .and_then(|x| x.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        has_usage,
                        tokens_in,
                        tokens_out,
                        timeline,
                        activity,
                        final_text,
                        agent_name,
                        stopped: meta
                            .and_then(|x| x.get("stopped"))
                            .and_then(|x| x.as_bool())
                            .unwrap_or(false),
                        thinking,
                        steps,
                        retry,
                        live_status,
                        run_usage: usage.map(crate::stream_accum::RunUsage::from_json),
                        artifacts: meta
                            .and_then(|x| x.get("artifacts"))
                            .and_then(RunArtifacts::from_json),
                        attachments: meta
                            .and_then(|x| x.get("attachments"))
                            .and_then(|x| x.as_array())
                            .map(|files| files.iter().map(ChatAttachment::from_json).collect())
                            .unwrap_or_default(),
                        metadata: meta.cloned().unwrap_or(serde_json::Value::Null),
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_retry(v: &serde_json::Value) -> Option<crate::stream_accum::RetryNotice> {
    let attempt = v.get("attempt").and_then(|x| x.as_u64()).unwrap_or(0);
    let max = v.get("max").and_then(|x| x.as_u64()).unwrap_or(0);
    if attempt == 0 && max == 0 {
        return None;
    }
    Some(crate::stream_accum::RetryNotice {
        attempt,
        max,
        at: v.get("at").and_then(|x| x.as_u64()).unwrap_or(0),
    })
}

/// Shared assembly: UI state + workspace list + per-workspace chat pages +
/// open-tab message payloads.
fn build_snapshot(
    ui: &serde_json::Value,
    workspaces: &serde_json::Value,
    pages: &[(String, serde_json::Value)],
    messages: &[(String, serde_json::Value)],
) -> ChatSnapshot {
    let open_tabs: Vec<String> = ui
        .get("open_tabs")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(canonical_chat_key))
                .collect()
        })
        .unwrap_or_default();
    let active_tab = canonical_chat_key(&str_of(ui, "active_tab"));
    let pinned_chats: Vec<String> = ui
        .get("pinned_chats")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(canonical_chat_key))
                .collect()
        })
        .unwrap_or_default();
    let chats_filter = normalize_filter(&str_of(ui, "chats_filter"));
    let mut workspaces_out = Vec::new();
    let mut meta: HashMap<String, String> = HashMap::new();
    if let Some(list) = workspaces.get("workspaces").and_then(|x| x.as_array()) {
        for w in list {
            let info = parse_workspace_info(w);
            meta.insert(info.id.clone(), info.name.clone());
            workspaces_out.push(info);
        }
    }
    let mut chats = Vec::new();
    for (workspace_id, page) in pages {
        let name = meta.get(workspace_id).cloned().unwrap_or_default();
        if let Some(list) = page.get("chats").and_then(|x| x.as_array()) {
            for c in list {
                chats.push(parse_chat(c, workspace_id, &name));
            }
        }
    }
    // The reference UI's sidebar orders by recency across workspaces.
    chats.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    let mut message_map = HashMap::new();
    for (key, payload) in messages {
        message_map.insert(key.clone(), parse_messages(payload));
    }
    ChatSnapshot {
        open_tabs,
        active_tab,
        pinned_chats,
        chats_filter,
        workspaces: workspaces_out,
        messages: message_map,
        chats,
    }
}

// ── Native fetch ──────────────────────────────────────────────────────────

#[cfg(not(target_arch = "wasm32"))]
fn fetch_snapshot(host: &str, port: u16) -> Result<ChatSnapshot, String> {
    let empty = serde_json::json!({});
    let ui = crate::transport::get_json(host, port, "/api/ui/state").unwrap_or(empty.clone());
    let workspaces = crate::transport::get_json(host, port, "/api/workspaces")?;
    let mut entries = Vec::new();
    if let Some(list) = workspaces.get("workspaces").and_then(|x| x.as_array()) {
        for w in list {
            let (id, _, chat_count) = parse_workspace(w);
            // Missing project workspaces return no chats; the reference UI still polls
            // them, but a cold boot with 100 stale entries is all round-trip.
            let exists = w.get("exists").and_then(|x| x.as_bool()).unwrap_or(true);
            if id.is_empty() || chat_count <= 0 || !exists {
                continue;
            }
            entries.push(id);
        }
    }
    let mut pages = Vec::new();
    for id in &entries {
        if let Ok(page) =
            crate::transport::get_json(host, port, &format!("/api/workspaces/{id}/chats"))
        {
            pages.push((id.clone(), page));
        }
    }
    let tabs: Vec<String> = ui
        .get("open_tabs")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let mut messages = Vec::new();
    for key in &tabs {
        let Some((ws, chat)) = key.split_once(':') else {
            continue;
        };
        if let Ok(page) =
            crate::transport::get_json(host, port, &format!("/api/workspaces/{ws}/chats/{chat}"))
        {
            messages.push((key.clone(), page));
        }
    }
    Ok(build_snapshot(&ui, &workspaces, &pages, &messages))
}

/// Kick off one full snapshot fetch (no-op while a fetch is in flight).
pub fn refresh(chats: &mut ChatsState) {
    if chats.loading {
        return;
    }
    chats.loading = true;
    chats.error = None;
    let tx = ensure_channel(chats);
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let result = fetch_snapshot_wasm().await;
        let _ = tx.send(ChatsMsg::Snapshot(result));
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let host = crate::rune_transcript::api_host();
        let host = host.as_str();
        let port = crate::rune_transcript::api_port();
        let _ = tx.send(ChatsMsg::Snapshot(fetch_snapshot(host, port)));
    });
}

/// Refresh one chat's history (sidebar/tab open on a chat that was not an open
/// tab at boot).
pub fn refresh_messages(chats: &mut ChatsState, workspace_id: &str, chat_id: &str) {
    let key = format!("{workspace_id}:{chat_id}");
    let tx = ensure_channel(chats);
    let ws = workspace_id.to_string();
    let chat = chat_id.to_string();
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let path = format!("/api/workspaces/{ws}/chats/{chat}");
        let Ok(value) = crate::transport::fetch_json(&path).await else {
            return;
        };
        let rows = parse_messages(&value);
        let _ = tx.send(ChatsMsg::Messages { key, rows });
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let host = crate::rune_transcript::api_host();
        let host = host.as_str();
        let port = crate::rune_transcript::api_port();
        let rows =
            crate::transport::get_json(host, port, &format!("/api/workspaces/{ws}/chats/{chat}"))
                .map(|v| parse_messages(&v))
                .unwrap_or_default();
        let _ = tx.send(ChatsMsg::Messages { key, rows });
    });
}

/// Poll `/api/runs/active` (the reference UI `RUN_POLL_MS = 2500`). One request at a
/// time; a failure leaves the last known dot in place (`fetchActiveRun` is
/// caught in the reference UI too).
pub fn refresh_active_run(chats: &mut ChatsState) {
    if chats.run_loading {
        return;
    }
    chats.run_loading = true;
    let tx = ensure_channel(chats);
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let result = match crate::transport::fetch_json("/api/runs/active").await {
            Ok(v) => Ok(crate::cloud::CloudActive::from_json(&v)),
            Err(e) => Err(e),
        };
        let _ = tx.send(ChatsMsg::ActiveRun(result));
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let host = crate::rune_transcript::api_host();
        let host = host.as_str();
        let port = crate::rune_transcript::api_port();
        let result = crate::cloud::CloudActive::fetch(host, port);
        let _ = tx.send(ChatsMsg::ActiveRun(result));
    });
}

/// Persist the session layout (`PUT /api/ui/state`), the reference UI's 400ms debounce
/// handled by the caller (`ui_dirty_at`). Fire-and-forget: a failure clears
/// `ui_saved` so the next poll retries.
pub fn save_ui_state(chats: &mut ChatsState, payload: serde_json::Value) {
    if chats.ui_saving {
        return;
    }
    chats.ui_saving = true;
    chats.ui_saved = payload.to_string();
    let tx = ensure_channel(chats);
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let result = crate::transport::fetch_send("PUT", "/api/ui/state", Some(&payload))
            .await
            .map(|_| ());
        let _ = tx.send(ChatsMsg::Saved(result));
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let host = crate::rune_transcript::api_host();
        let host = host.as_str();
        let port = crate::rune_transcript::api_port();
        let result =
            crate::transport::send_json(host, port, "PUT", "/api/ui/state", &payload).map(|_| ());
        let _ = tx.send(ChatsMsg::Saved(result));
    });
}

/// Optimistic rename's write (`PUT …/title`). A failure asks the UI to refetch
/// The server list, which restores the old title (the reference UI `.catch(forceRefresh)`).
pub fn rename_chat(chats: &mut ChatsState, workspace_id: &str, chat_id: &str, title: &str) {
    let body = serde_json::json!({ "title": title });
    write_chat(chats, workspace_id, chat_id, "PUT", "title", body);
}

/// Optimistic delete's write (`DELETE …/chats/{id}`).
pub fn delete_chat(chats: &mut ChatsState, workspace_id: &str, chat_id: &str) {
    write_chat(
        chats,
        workspace_id,
        chat_id,
        "DELETE",
        "",
        serde_json::json!({}),
    );
}

fn write_chat(
    chats: &mut ChatsState,
    workspace_id: &str,
    chat_id: &str,
    method: &'static str,
    suffix: &'static str,
    body: serde_json::Value,
) {
    let ws = workspace_id.to_string();
    let chat = chat_id.to_string();
    let tx = ensure_channel(chats);
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let mut path = format!("/api/workspaces/{ws}/chats/{chat}");
        if !suffix.is_empty() {
            path.push('/');
            path.push_str(suffix);
        }
        if crate::transport::fetch_send(method, &path, Some(&body))
            .await
            .is_err()
        {
            let _ = tx.send(ChatsMsg::RefreshNeeded);
        }
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let host = crate::rune_transcript::api_host();
        let host = host.as_str();
        let port = crate::rune_transcript::api_port();
        let mut path = format!("/api/workspaces/{ws}/chats/{chat}");
        if !suffix.is_empty() {
            path.push('/');
            path.push_str(suffix);
        }
        if crate::transport::send_json(host, port, method, &path, &body).is_err() {
            let _ = tx.send(ChatsMsg::RefreshNeeded);
        }
    });
}

/// Write a batch of finished messages, then fetch the chat once. The reference UI does
/// The same (`finishHouseMessage` posts, then `fetchChat`), so the transcript
/// settles on the server's canonical ids/timestamps.
pub fn persist_messages(chats: &mut ChatsState, saves: Vec<ChatSave>) {
    if saves.is_empty() {
        return;
    }
    let key = format!("{}:{}", saves[0].workspace_id, saves[0].chat_id);
    let ws = saves[0].workspace_id.clone();
    let chat = saves[0].chat_id.clone();
    let tx = ensure_channel(chats);
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        for save in &saves {
            let path = format!(
                "/api/workspaces/{}/chats/{}/messages",
                save.workspace_id, save.chat_id
            );
            if crate::transport::fetch_send("POST", &path, Some(&message_body(save)))
                .await
                .is_err()
            {
                return;
            }
        }
        let path = format!("/api/workspaces/{ws}/chats/{chat}");
        let Ok(value) = crate::transport::fetch_json(&path).await else {
            return;
        };
        let rows = parse_messages(&value);
        let _ = tx.send(ChatsMsg::Messages { key, rows });
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let host = crate::rune_transcript::api_host();
        let host = host.as_str();
        let port = crate::rune_transcript::api_port();
        for save in &saves {
            let path = format!(
                "/api/workspaces/{}/chats/{}/messages",
                save.workspace_id, save.chat_id
            );
            if crate::transport::send_json(host, port, "POST", &path, &message_body(save)).is_err()
            {
                // Keep the finalized row visible; a transient write failure
                // must not blank the transcript.
                return;
            }
        }
        let path = format!("/api/workspaces/{ws}/chats/{chat}");
        let Ok(value) = crate::transport::get_json(host, port, &path) else {
            return;
        };
        let rows = parse_messages(&value);
        let _ = tx.send(ChatsMsg::Messages { key, rows });
    });
}

fn message_body(save: &ChatSave) -> serde_json::Value {
    let mut body = serde_json::json!({"role": save.role, "content": save.content});
    if !save.metadata.is_null() {
        body["metadata"] = save.metadata.clone();
    }
    body
}

/// Drain a transcript's queued writes into one POST+GET batch.
pub fn drain_pending_saves(
    chats: &mut ChatsState,
    thread: &mut crate::rune_transcript::RuneTranscriptState,
) -> bool {
    if thread.pending_saves.is_empty() {
        return false;
    }
    let saves = std::mem::take(&mut thread.pending_saves);
    persist_messages(chats, saves);
    true
}

/// Refresh a chat after an aborted turn's terminal frame settles.
pub fn drain_refresh(
    chats: &mut ChatsState,
    thread: &mut crate::rune_transcript::RuneTranscriptState,
) -> bool {
    let Some((workspace_id, chat_id)) = thread.refresh_chat.take() else {
        return false;
    };
    if workspace_id.trim().is_empty() || chat_id.trim().is_empty() {
        return false;
    }
    refresh_messages(chats, &workspace_id, &chat_id);
    true
}

// ── Browser fetch ─────────────────────────────────────────────────────────

#[cfg(target_arch = "wasm32")]
async fn fetch_snapshot_wasm() -> Result<ChatSnapshot, String> {
    let empty = serde_json::json!({});
    let ui = crate::transport::fetch_json("/api/ui/state")
        .await
        .unwrap_or(empty.clone());
    let workspaces = crate::transport::fetch_json("/api/workspaces").await?;
    let mut entries = Vec::new();
    if let Some(list) = workspaces.get("workspaces").and_then(|x| x.as_array()) {
        for w in list {
            let (id, _, chat_count) = parse_workspace(w);
            // Missing project workspaces return no chats; the reference UI still polls
            // them, but a cold boot with 100 stale entries is all round-trip.
            let exists = w.get("exists").and_then(|x| x.as_bool()).unwrap_or(true);
            if id.is_empty() || chat_count <= 0 || !exists {
                continue;
            }
            entries.push(id);
        }
    }
    let mut pages = Vec::new();
    for id in &entries {
        if let Ok(page) = crate::transport::fetch_json(&format!("/api/workspaces/{id}/chats")).await
        {
            pages.push((id.clone(), page));
        }
    }
    let tabs: Vec<String> = ui
        .get("open_tabs")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let mut messages = Vec::new();
    for key in &tabs {
        let Some((ws, chat)) = key.split_once(':') else {
            continue;
        };
        if let Ok(page) =
            crate::transport::fetch_json(&format!("/api/workspaces/{ws}/chats/{chat}")).await
        {
            messages.push((key.clone(), page));
        }
    }
    Ok(build_snapshot(&ui, &workspaces, &pages, &messages))
}

// ── Canvas layout (`canvasGraph.ts`) ──────────────────────────────────────

const ROOT_WIDTH: f32 = 468.0;
const CHILD_WIDTH: f32 = 468.0;
const ROOT_GAP: f32 = 120.0;
const CHILD_GAP: f32 = 64.0;
const LEVEL_GAP: f32 = 470.0;
const MAX_DEPTH: usize = 3;
const MAX_NODES: usize = 60;
const MAX_CHILDREN: usize = 12;

#[derive(Debug, Clone)]
struct Node {
    key: String,
    chat: ChatSummary,
    depth: usize,
    parent: Option<String>,
    children: Vec<String>,
    hidden_children: usize,
    is_tab: bool,
}

/// One laid-out card: id + position + tree metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct GraphCard {
    pub id: String,
    pub workspace_id: String,
    pub chat_id: String,
    pub title: String,
    pub subtitle: String,
    pub x: f32,
    pub y: f32,
    pub compact: bool,
    pub is_tab: bool,
    pub depth: usize,
    /// Parent card id when this card nests under another (`CanvasItem.parentItemId`).
    pub parent_item_id: Option<String>,
}

/// Tidy-tree placement, line for line from `buildCanvasGraph`.
pub fn layout(snapshot: &ChatSnapshot) -> (Vec<GraphCard>, Vec<(String, String)>) {
    fn node_width(depth: usize) -> f32 {
        if depth == 0 {
            ROOT_WIDTH
        } else {
            CHILD_WIDTH
        }
    }

    fn width_of(
        key: &str,
        memo: &mut HashMap<String, f32>,
        nodes: &[Node],
        index: &HashMap<String, usize>,
    ) -> f32 {
        if let Some(w) = memo.get(key) {
            return *w;
        }
        let Some(&ix) = index.get(key) else {
            return 0.0;
        };
        let node = &nodes[ix];
        let own = node_width(node.depth);
        let width = if node.children.is_empty() {
            own
        } else {
            let mut sum = 0.0;
            for (i, child) in node.children.iter().enumerate() {
                sum += width_of(child, memo, nodes, index) + if i > 0 { CHILD_GAP } else { 0.0 };
            }
            own.max(sum)
        };
        memo.insert(key.to_string(), width);
        width
    }

    fn place(
        key: &str,
        left: f32,
        nodes: &[Node],
        index: &HashMap<String, usize>,
        memo: &mut HashMap<String, f32>,
        positions: &mut HashMap<String, (f32, f32)>,
    ) -> f32 {
        let Some(&ix) = index.get(key) else {
            return left;
        };
        let node = &nodes[ix];
        let width = width_of(key, memo, nodes, index);
        let own = node_width(node.depth);
        let y = node.depth as f32 * LEVEL_GAP;
        if node.children.is_empty() {
            positions.insert(key.to_string(), (left + (width - own) / 2.0, y));
            return left + width;
        }
        let mut child_widths = 0.0;
        for (i, child) in node.children.iter().enumerate() {
            child_widths +=
                width_of(child, memo, nodes, index) + if i > 0 { CHILD_GAP } else { 0.0 };
        }
        let mut cursor = left + (width - child_widths).max(0.0) / 2.0;
        for child in &node.children {
            cursor = place(child, cursor, nodes, index, memo, positions) + CHILD_GAP;
        }
        positions.insert(key.to_string(), (left + (width - own) / 2.0, y));
        left + width
    }

    #[allow(clippy::too_many_arguments)]
    fn visit(
        parent_key: &str,
        depth: usize,
        nodes: &mut Vec<Node>,
        index: &mut HashMap<String, usize>,
        by_key: &HashMap<String, ChatSummary>,
        visited: &mut std::collections::HashSet<String>,
        total: &mut usize,
    ) {
        if depth >= MAX_DEPTH {
            return;
        }
        let Some(&parent_ix) = index.get(parent_key) else {
            return;
        };
        let parent_ws = nodes[parent_ix].chat.workspace_id.clone();
        let parent_chat_id = nodes[parent_ix].chat.id.clone();
        let mut candidates: Vec<(String, ChatSummary)> = by_key
            .iter()
            .filter(|(key, chat)| {
                key.as_str() != parent_key
                    && chat.parent_chat_id.as_deref() == Some(parent_chat_id.as_str())
                    && chat
                        .parent_workspace_id
                        .as_deref()
                        .unwrap_or(chat.workspace_id.as_str())
                        == parent_ws
            })
            .map(|(k, c)| (k.clone(), c.clone()))
            .collect();
        candidates.sort_by(|a, b| a.1.updated_at.cmp(&b.1.updated_at));
        let child_depth = depth + 1;
        let candidate_count = candidates.len();
        let mut added = 0usize;
        for (key, chat) in candidates {
            if *total >= MAX_NODES || added >= MAX_CHILDREN {
                break;
            }
            if visited.contains(&key) {
                continue;
            }
            if let Some(&ix) = index.get(&key) {
                nodes[ix].depth = child_depth;
                nodes[ix].parent = Some(parent_key.to_string());
            } else {
                let ix = nodes.len();
                index.insert(key.clone(), ix);
                nodes.push(Node {
                    key: key.clone(),
                    chat,
                    depth: child_depth,
                    parent: Some(parent_key.to_string()),
                    children: Vec::new(),
                    hidden_children: 0,
                    is_tab: false,
                });
                *total += 1;
            }
            visited.insert(key.clone());
            nodes[parent_ix].children.push(key.clone());
            added += 1;
            visit(&key, child_depth, nodes, index, by_key, visited, total);
        }
        nodes[parent_ix].hidden_children = candidate_count.saturating_sub(added);
    }

    let mut by_key: HashMap<String, ChatSummary> = HashMap::new();
    for chat in &snapshot.chats {
        by_key.insert(chat.key(), chat.clone());
    }
    let mut nodes: Vec<Node> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut tab_keys: Vec<String> = Vec::new();
    for key in &snapshot.open_tabs {
        if index.contains_key(key) {
            continue;
        }
        let Some((ws, chat_id)) = key.split_once(':') else {
            continue;
        };
        let chat = by_key.get(key).cloned().unwrap_or_else(|| ChatSummary {
            id: chat_id.to_string(),
            workspace_id: ws.to_string(),
            title: "Untitled".to_string(),
            ..ChatSummary::default()
        });
        index.insert(key.clone(), nodes.len());
        nodes.push(Node {
            key: key.clone(),
            chat,
            depth: 0,
            parent: None,
            children: Vec::new(),
            hidden_children: 0,
            is_tab: true,
        });
        tab_keys.push(key.clone());
    }
    // A tab whose parent tab is also open nests under it.
    let mut root_keys: Vec<String> = Vec::new();
    for key in &tab_keys {
        let node_index = index[key];
        let parent = nodes[node_index]
            .chat
            .parent_chat_id
            .as_ref()
            .map(|pid| {
                let pws = nodes[node_index]
                    .chat
                    .parent_workspace_id
                    .clone()
                    .unwrap_or_else(|| nodes[node_index].chat.workspace_id.clone());
                format!("{pws}:{pid}")
            })
            .filter(|pk| pk != key && index.contains_key(pk));
        if let Some(parent) = parent {
            nodes[node_index].parent = Some(parent);
        } else {
            root_keys.push(key.clone());
        }
    }
    let mut visited: std::collections::HashSet<String> = root_keys.iter().cloned().collect();
    let mut total = nodes.len();
    for root in &root_keys {
        visit(
            root,
            0,
            &mut nodes,
            &mut index,
            &by_key,
            &mut visited,
            &mut total,
        );
    }
    // Unvisited tabs are still roots (the reference UI promotes them before layout).
    for key in &tab_keys {
        if let Some(&ix) = index.get(key) {
            if !visited.contains(key) {
                nodes[ix].parent = None;
                nodes[ix].depth = 0;
                root_keys.push(key.clone());
                visited.insert(key.clone());
            }
        }
    }
    let mut memo = HashMap::new();
    let mut positions: HashMap<String, (f32, f32)> = HashMap::new();
    let mut cursor = 0.0;
    for root in &root_keys {
        cursor = place(root, cursor, &nodes, &index, &mut memo, &mut positions) + ROOT_GAP;
    }
    let forest_width = (cursor - ROOT_GAP).max(0.0);
    let shift_x = 72.0 - forest_width / 2.0;
    let shift_y = 64.0;
    let mut cards = Vec::new();
    let mut edges = Vec::new();
    for node in &nodes {
        let Some(&(x, y)) = positions.get(&node.key) else {
            continue;
        };
        let id = format!("chat:{}", node.key);
        if let Some(parent) = &node.parent {
            edges.push((format!("chat:{parent}"), id.clone()));
        }
        let parent_item_id = node.parent.as_ref().map(|parent| format!("chat:{parent}"));
        cards.push(GraphCard {
            id,
            workspace_id: node.chat.workspace_id.clone(),
            chat_id: node.chat.id.clone(),
            title: display_title(&node.chat.title),
            subtitle: node.chat.actor().to_string(),
            x: (x + shift_x).round(),
            y: (y + shift_y).round(),
            compact: node.depth > 0,
            is_tab: node.is_tab,
            depth: node.depth,
            parent_item_id,
        });
    }
    (cards, edges)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(ws: &str, id: &str, title: &str, updated: &str) -> ChatSummary {
        ChatSummary {
            id: id.to_string(),
            workspace_id: ws.to_string(),
            title: title.to_string(),
            updated_at: updated.to_string(),
            ..ChatSummary::default()
        }
    }

    #[test]
    fn short_time_tiers_match_sidebar() {
        assert_eq!(relative_time_short(""), "");
        assert_eq!(relative_time_short("garbage"), "");
        // Just-minted stamps land in the `now` tier.
        assert_eq!(
            relative_time_short(&crate::rune_transcript::now_iso()),
            "now"
        );
    }

    #[test]
    fn layout_matches_reference_root_position_for_one_tab() {
        let chat = chat("ws-harness", "a", "hello", "2026-01-01T00:00:00Z");
        let snapshot = ChatSnapshot {
            open_tabs: vec!["ws-harness:a".to_string()],
            active_tab: "ws-harness:a".to_string(),
            messages: HashMap::new(),
            chats: vec![chat],
            ..Default::default()
        };
        let (cards, edges) = layout(&snapshot);
        assert_eq!(cards.len(), 1);
        assert!(edges.is_empty());
        // One 468-wide root: forest 468 → shiftX = 72 - 234 = -162 → x = -162.
        assert_eq!(cards[0].id, "chat:ws-harness:a");
        assert_eq!(cards[0].x, -162.0);
        assert_eq!(cards[0].y, 64.0);
        assert!(!cards[0].compact);
    }

    #[test]
    fn persisted_timeline_drives_trace_and_answer() {
        let payload = serde_json::json!({"messages": [{
            "id": "m1",
            "role": "assistant",
            "content": "The answer.",
            "timestamp": "2026-11-12T12:00:00Z",
            "metadata": {
                "isTrace": true,
                "duration": "8s",
                "liveTimeline": [
                    {"type": "reasoning", "text": "thinking"},
                    {"type": "tool", "ev": {"id": "1", "name": "grep", "status": "done", "ok": false, "ms": 9, "preview": "Error: no target"}},
                    {"type": "text", "text": "The answer."}
                ],
                "usage": {"total_input_tokens": 12, "total_output_tokens": 3}
            }
        }]});
        let rows = parse_messages(&payload);
        let row = &rows[0];
        assert_eq!(row.role, "agent");
        assert_eq!(row.body, "The answer.");
        assert_eq!(row.final_text, "The answer.");
        assert_eq!(row.activity.len(), 2);
        assert!(row.show_trace);
        assert!(!row.hide_body);
        assert_eq!(row.tokens_in, 12);
        assert_eq!(row.tokens_out, 3);
        assert_eq!(row.timeline.len(), 3);
    }

    #[test]
    fn duration_only_trace_keeps_the_worked_for_header() {
        let payload = serde_json::json!({"messages": [{
            "id": "m-duration",
            "role": "assistant",
            "content": "Done.",
            "timestamp": "2026-11-12T12:00:00Z",
            "metadata": {
                "isTrace": true,
                "duration": "10s"
            }
        }]});
        let rows = parse_messages(&payload);
        let row = &rows[0];
        assert_eq!(row.role, "agent");
        assert_eq!(row.duration, "10s");
        // No timeline was recorded, but the run still has a duration. The
        // header must mount so the turn can be opened and accounted for.
        assert!(row.activity.is_empty());
        assert!(row.show_trace);
    }

    #[test]
    fn thinking_fallback_and_stopped_parse() {
        let payload = serde_json::json!({"messages": [{
            "id": "m2",
            "role": "agent",
            "content": "partial",
            "metadata": {
                "isTrace": true,
                "thinking": "why",
                "stopped": true,
                "kind": "aborted"
            }
        }]});
        let rows = parse_messages(&payload);
        let row = &rows[0];
        assert_eq!(row.thinking, "why");
        assert!(row.stopped);
        assert_eq!(row.event, "aborted");
        assert_eq!(row.timeline.len(), 1);
        assert_eq!(row.activity.len(), 1);
        // A thinking-only timeline still owns the stored body as the final
        // reply; the Thought row must never hide the assistant's answer.
        assert_eq!(row.final_text, "partial");
        assert!(!row.hide_body);
        assert!(row.show_trace);
    }

    #[test]
    fn legacy_merged_agent_row_keeps_its_reply_after_reload() {
        // Exact shape persisted by master.63: server merges the assistant row
        // (`thinking`) into the agent row (`duration`/usage) without adding
        // `liveTimeline`. Reloading must still show the assistant reply.
        let payload = serde_json::json!({"messages": [{
            "id": "merged-agent",
            "role": "agent",
            "content": "Idle and ready — what would you like to do?",
            "timestamp": "2026-12-19T13:43:22.353Z",
            "metadata": {
                "isTrace": true,
                "steps": [],
                "thinking": "Trivial liveness probe; answer briefly.",
                "duration": "4s",
                "usage": {
                    "total_input_tokens": 8990,
                    "total_output_tokens": 48
                }
            }
        }]});
        let rows = parse_messages(&payload);
        let row = &rows[0];
        assert_eq!(
            row.final_text,
            "Idle and ready — what would you like to do?"
        );
        assert!(!row.hide_body);
        assert_eq!(row.activity.len(), 1, "thinking stays in Worked for");
        let mut state = crate::rune_transcript::RuneTranscriptState::new_empty();
        state.rows = crate::rune_canvas::rows_from_chat(&rows);
        let transcript = crate::transcript_bridge::build_transcript(&state);
        let opencode_kit::model::Message::Assistant(assistant) = &transcript.messages[0] else {
            panic!("merged legacy row must bridge to an assistant step");
        };
        let kinds: Vec<&str> = assistant
            .parts
            .iter()
            .map(|part| match part {
                opencode_kit::model::Part::Reasoning { .. } => "reasoning",
                opencode_kit::model::Part::Text { .. } => "text",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, vec!["reasoning", "text"]);
    }

    #[test]
    fn reasoning_is_added_when_the_timeline_only_has_work_and_text() {
        let payload = serde_json::json!({"messages": [{
            "id": "m-reasoning-gap",
            "role": "assistant",
            "content": "Answered.",
            "timestamp": "2026-11-12T12:00:00Z",
            "metadata": {
                "isTrace": true,
                "thinking": "Check the board first.",
                "liveTimeline": [
                    {"type": "tool", "ev": {"id": "1", "name": "grep", "status": "done", "ok": true}},
                    {"type": "text", "text": "Answered."}
                ]
            }
        }]});
        let rows = parse_messages(&payload);
        let timeline = &rows[0].timeline;
        assert!(
            matches!(
                timeline.first(),
                Some(crate::stream_accum::StreamSegment::Reasoning { text, .. })
                    if text == "Check the board first."
            ),
            "reasoning should lead the timeline: {timeline:?}"
        );
        assert!(
            rows[0].activity.iter().any(|segment| matches!(
                segment,
                crate::stream_accum::StreamSegment::Reasoning { .. }
            )),
            "the trace body should include the recovered reasoning"
        );
    }

    #[test]
    fn user_content_is_not_run_through_the_stream_cleanups() {
        let payload = serde_json::json!({"messages": [{
            "id": "u1",
            "role": "user",
            "content": "Asked.✓ Done — keep my prompt verbatim"
        }]});
        let rows = parse_messages(&payload);
        assert_eq!(rows[0].body, "Asked.✓ Done — keep my prompt verbatim");
        assert!(!rows[0].hide_body);
        assert!(!rows[0].show_trace);
        assert!(rows[0].activity.is_empty());
    }

    #[test]
    fn internal_transport_rows_are_filtered_by_the_home_view() {
        let payload = serde_json::json!({"messages": [{
            "id": "m3",
            "role": "user",
            "content": "[DELEGATION RESULT] hidden"
        }]});
        let rows = parse_messages(&payload);
        assert_eq!(rows[0].body, "[DELEGATION RESULT] hidden");
    }

    #[test]
    fn legacy_filters_and_tab_keys_normalize_to_canonical() {
        assert_eq!(normalize_filter("general"), "main");
        assert_eq!(normalize_filter("personal"), "main");
        assert_eq!(normalize_filter("house"), "main");
        assert_eq!(normalize_filter("main"), "main");
        assert_eq!(normalize_filter("coding"), "coding");
        assert_eq!(normalize_filter("nope"), "");
        assert_eq!(canonical_chat_key("_general:chat-1"), "ws-harness:chat-1");
        assert_eq!(canonical_chat_key("_personal:chat-2"), "ws-harness:chat-2");
        assert_eq!(canonical_chat_key("_dfd:chat-3"), "ws-dfd:chat-3");
        assert_eq!(canonical_chat_key("ws-abc:chat-4"), "ws-abc:chat-4");
        assert_eq!(canonical_chat_key(""), "");
    }

    #[test]
    fn created_at_parses_and_lookup_prefers_first_workspace() {
        let page = serde_json::json!({"chats": [
            {"id": "p", "title": "Parent", "createdAt": "2026-11-10T00:00:00Z",
             "updatedAt": "2026-11-11T00:00:00Z"},
            {"id": "c", "title": "Kid", "createdAt": "2026-11-09T00:00:00Z",
             "updatedAt": "2026-11-09T00:00:00Z", "parentChatId": "p"},
        ]});
        let mut all = Vec::new();
        for c in page["chats"].as_array().expect("chats") {
            all.push(parse_chat(c, "ws-a", "Alpha"));
        }
        assert_eq!(all[0].created_at, "2026-11-10T00:00:00Z");
        assert_eq!(all[1].parent_chat_id.as_deref(), Some("p"));
        // A duplicate id in a later workspace never overwrites the first.
        all.push(parse_chat(
            &serde_json::json!({"id": "p", "title": "Shadow"}),
            "ws-b",
            "Beta",
        ));
        let lookup = parent_lookup(&all);
        assert_eq!(lookup["p"], ("Parent".to_string(), "Alpha".to_string()));
    }

    #[test]
    fn artifacts_parse_structured_and_legacy() {
        // Structured `files` win with stats, diffs, explicit totals.
        let page = serde_json::json!({"messages": [
            {"id": "a1", "role": "assistant", "content": "done",
             "metadata": {"artifacts": {
                 "run_id": "run-7",
                 "total_additions": 10, "total_deletions": 3,
                 "tests_passing": true,
                 "files": [
                     {"path": "src/main.rs", "status": "modified",
                      "additions": 8, "deletions": 2, "diff": "@@ -1 +1 @@\n-a\n+b\n"},
                     {"path": "new.txt", "status": "added", "additions": 2},
                 ]}}},
            {"id": "a2", "role": "assistant", "content": "done",
             "metadata": {"artifacts": {
                 "files_created": ["b.txt"], "files_deleted": ["old.txt"]}}},
            {"id": "a3", "role": "assistant", "content": "plain",
             "metadata": {"artifacts": {"files": []}}},
        ]});
        let rows = parse_messages(&page);
        assert_eq!(rows.len(), 3);
        let art = rows[0].artifacts.as_ref().expect("structured parsed");
        assert_eq!(art.run_id, "run-7");
        assert_eq!(art.files.len(), 2);
        assert_eq!(art.files[0].status, ArtifactStatus::Modified);
        assert_eq!(art.files[1].status, ArtifactStatus::Added);
        assert_eq!(art.additions(), 10, "explicit totals win");
        assert_eq!(art.deletions(), 3);
        assert!(art.tests_passing);
        assert!(art.files[0].diff.contains("@@"));
        // Legacy path lists: zero stats, no diffs, summed totals.
        let legacy = rows[1].artifacts.as_ref().expect("legacy parsed");
        assert_eq!(legacy.files.len(), 2);
        assert_eq!(legacy.files[0].status, ArtifactStatus::Added);
        assert_eq!(legacy.files[1].status, ArtifactStatus::Deleted);
        assert_eq!(legacy.additions(), 0, "sums the per-file stats");
        assert!(rows[2].artifacts.is_none(), "empty files render nothing");
    }

    #[test]
    fn layout_nests_child_under_parent() {
        let mut parent = chat("ws-harness", "p", "parent", "2026-01-01T00:00:00Z");
        parent.message_count = 2;
        let mut child = chat(
            "ws-harness",
            "c",
            "parent · General",
            "2026-01-02T00:00:00Z",
        );
        child.parent_chat_id = Some("p".to_string());
        let snapshot = ChatSnapshot {
            open_tabs: vec!["ws-harness:p".to_string()],
            active_tab: "ws-harness:p".to_string(),
            messages: HashMap::new(),
            chats: vec![parent, child],
            ..Default::default()
        };
        let (cards, edges) = layout(&snapshot);
        assert_eq!(cards.len(), 2);
        assert_eq!(edges.len(), 1);
        assert_eq!(
            edges[0],
            ("chat:ws-harness:p".into(), "chat:ws-harness:c".into())
        );
        let child = cards.iter().find(|c| c.chat_id == "c").unwrap();
        assert!(child.compact);
        assert_eq!(child.depth, 1);
    }
}
