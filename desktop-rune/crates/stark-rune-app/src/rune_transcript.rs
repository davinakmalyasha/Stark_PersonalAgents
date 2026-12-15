//! Real Rune transcript view — MessageStream port with virtualized rows.
//!
//! Only compiled with `--features rune-real` (needs the pinned `rune` checkout
//! + GPU at snap time; unit tests below the `cfg` stay GPU-free).
//!
//! Rune mapping, 1:1 with `crates/rune/README.md`:
//! - scroll viewport: `.scroll(ScrollSpec { stick_bottom: true })` on a
//!   height-bounded column (`.h_full().min_h(0.0)` — flex `.grow` collapses
//!   unbounded viewports to 0pt).
//! - growth stack: `.growth(GrowthSpec::default())` + lazy
//!   `.virtual_rows(count, EST, key, build)` as the viewport's first child;
//!   rows keyed by message id with internal padding (never stack gaps/margins).
//!   Eager `.virtualize` + prebuilt children is a perf bug Rune warns on;
//!   handlers find items by key, never by index.
//! - headless PNG: `stark-rune --rune-snap out.png [--rune-scene name]`
//!   runs `rune::App` headless (`--snap`); tree via `--tree`.

use serde_json::Value;
use std::borrow::Cow;

use rune::{col, row, text, AppSpec, Cx, El, GrowthSpec, ScrollFade, ScrollSpec, TextEdit};
use rune_kit::{ScrollBar, ScrollBarStyle};
#[cfg(any(test, feature = "rune-snap"))]
use stark_kit::transcript::TranscriptRow;
use stark_kit::transcript::ESTIMATED_ROW_H;

use crate::chats::{ChatAttachment, ChatMsgRow};
use crate::stream_accum::{
    RetryNotice, RunStatusNotice, RunUsage, StreamAccum, StreamSegment, TraceStep,
};

/// Result of the blocking `/rewind` + `GET chat` work: the restored prompt
/// and the canonical truncated history. The clicked id is kept so the UI can
/// apply the reference UI's defensive slice even though the server already truncated.
#[derive(Debug, Clone)]
pub struct RewindOk {
    pub row_id: String,
    pub prompt: String,
    /// The clicked user message's `metadata.attachments`; the reference UI restores the
    /// draft deck from the clicked message, not from the rewind response.
    pub attachments: Vec<ChatAttachment>,
    pub rows: Vec<ChatMsgRow>,
}

#[path = "rune_transcript/activity.rs"]
pub(crate) mod activity;
#[path = "rune_transcript/md_render.rs"]
mod md_render;

/// Row content fed to both the pure window math and the Rune view.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RowData {
    pub key: String,
    pub role: &'static str,
    pub body: String,
    /// Persisted `content` before `presentStream` moved text into the
    /// timeline (MessageStream dedupe/rail read the raw message).
    pub raw_body: String,
    /// ISO-8601 creation stamp (`CanvasChatBubble clock()` renders it as
    /// `hh:MM AM/PM` in the bubble foot). Empty for scene fixtures.
    pub at: String,
    /// `metadata.attachments` for user rows: image previews + file chips
    /// inside the bubble (`MessageBubble`'s `.message-attachments`).
    pub attachments: Vec<ChatAttachment>,
    /// `metadata.duration` for the "Worked for …" trace divider.
    pub duration: String,
    pub show_trace: bool,
    pub hide_body: bool,
    /// `metadata.kind` for `SessionEventDivider`: `"aborted"` or `"compaction"`.
    pub event: String,
    /// Compaction token metadata for `SessionEventDivider`.
    pub event_tokens_before: u64,
    pub event_input: u64,
    pub event_output: u64,
    /// Compaction projection (`metadata.status/summary/error`): the quiet
    /// divider's outcome, expandable summary, and failure card text.
    pub event_status: String,
    pub event_summary: String,
    pub event_error_type: String,
    pub event_error_message: String,
    /// `metadata.usage` present: the reference UI shows the token/time footer only then.
    pub has_usage: bool,
    /// `metadata.usage.total_input_tokens` / `total_output_tokens`.
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// Live agent name (`streaming.agent || getAssistantName()`).
    pub agent_name: String,
    /// The row is the active run: timeline inline, no completed trace shell.
    pub is_streaming: bool,
    /// `metadata.stopped` — "Stopped — partial response kept".
    pub stopped: bool,
    /// Persisted `metadata.liveTimeline`, or the live accumulator's segments.
    pub timeline: Vec<StreamSegment>,
    /// `presentStream(...).activitySegments` cached for persisted rows.
    pub activity: Vec<StreamSegment>,
    /// `presentStream(...).finalText` cached for persisted rows.
    pub final_text: String,
    /// `metadata.thinking`, used as a reasoning segment when no timeline exists.
    pub thinking: String,
    /// Legacy `metadata.steps`.
    pub steps: Vec<TraceStep>,
    /// Completed "Worked for …" accordion open.
    pub trace_open: bool,
    /// Frame-clock millis of the last open/close. The body fades on this
    /// clock (180 ms) while the completed row folds; `None` means the body is
    /// already settled (history rows loaded open, or a finished close).
    pub trace_anim_at: Option<u64>,
    /// Per-tool-group open state. Absence means the reference UI's default.
    pub tool_open: std::collections::HashMap<String, bool>,
    /// Live fold owned by the row (never duplicated in app state).
    pub accum: Option<StreamAccum>,
    /// Ephemeral reconnect notice while streaming.
    pub retry: Option<RetryNotice>,
    /// Compaction / context notice while streaming.
    pub live_status: Option<RunStatusNotice>,
    /// Current run's tokens, persisted into `metadata.usage`.
    pub run_usage: Option<RunUsage>,
    /// Persisted file summary (`metadata.artifacts`); live rows read the
    /// accumulator's copy instead. `None` renders no panel.
    pub artifacts: Option<crate::chats::RunArtifacts>,
    /// Every run in this user turn, in order. Only the turn owner carries
    /// them; one run is left empty and built from this row's activity/text.
    pub turn_runs: Vec<TurnRun>,
    /// Raw persisted `metadata` (mentions/secrets/quotes for canonical
    /// user parse); `Null` for live/demo rows that never carried it.
    pub metadata: serde_json::Value,
}

/// One run's work inside a turn, kept whole so commentary and the answer stay
/// in the places opencode-rune's `fold_with` puts them. A durable agent can
/// wake for a child result and run again inside the same user turn; each run
/// keeps its own answer, but the turn shows one `Worked for …` header.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TurnRun {
    pub activity: Vec<StreamSegment>,
    pub final_text: String,
    pub duration: String,
    pub agent_name: String,
    pub stopped: bool,
}

/// Fold every run between two user prompts into one opencode-style turn.
///
/// A durable agent can be woken again by a child result (`[AGENT RESULT]`),
/// which creates a second persisted assistant row for the same request. The
/// transcript keeps one `Worked for …` header for that turn: the last run owns
/// the header and final answer, its activity is prefixed with the earlier runs,
/// and their interim replies become `Update` rows inside the trace. The last
/// run's own final response is left untouched.
fn trace_run(row: &RowData) -> bool {
    row.show_trace
        || !row.duration.is_empty()
        || !row.activity.is_empty()
        || !row.timeline.is_empty()
}

pub(crate) fn turn_runs_of(row: &RowData) -> Vec<TurnRun> {
    if !row.turn_runs.is_empty() {
        return row.turn_runs.clone();
    }
    vec![TurnRun {
        activity: row_segments(row),
        final_text: row.final_text.trim().to_string(),
        duration: row.duration.clone(),
        agent_name: row.agent_name.clone(),
        stopped: row.stopped,
    }]
}

fn row_segments(row: &RowData) -> Vec<StreamSegment> {
    if !row.activity.is_empty() {
        row.activity.clone()
    } else if !row.timeline.is_empty() {
        row.timeline.clone()
    } else {
        activity::project_steps(&row.steps)
    }
}

fn empty_agent(row: &RowData) -> bool {
    row.role == "agent"
        && row.event.is_empty()
        && !row.is_streaming
        && !row.show_trace
        && row.duration.is_empty()
        && row.body.trim().is_empty()
        && row.final_text.trim().is_empty()
        && row.activity.is_empty()
        && row.timeline.is_empty()
}

pub(crate) fn coalesce_agent_turns(rows: &mut Vec<RowData>) {
    // The server also persists a `kind=aborted` divider with its own Retry.
    // The red error row is the one notice the transcript keeps.
    rows.retain(|row| row.event != "aborted");

    let mut user = 0;
    while user < rows.len() {
        if rows[user].role != "user" {
            user += 1;
            continue;
        }
        let start = user + 1;
        let mut end = start;
        while end < rows.len() && rows[end].role != "user" {
            end += 1;
        }
        let agents: Vec<usize> = (start..end)
            .filter(|&index| {
                let row = &rows[index];
                row.role == "agent"
                    && !row.is_streaming
                    && row.accum.is_none()
                    && row.event.is_empty()
            })
            .collect();
        let traced = agents
            .iter()
            .filter(|&&index| trace_run(&rows[index]))
            .count();
        if traced < 2 {
            // A stopped turn has a traced partial plus an empty assistant
            // copy and the error row. Remove only the empty copy; never touch
            // isolated history rows that simply carry no body.
            let has_error = rows[start..end].iter().any(|row| row.role == "error");
            if traced == 1 || has_error {
                for &index in agents.iter().rev() {
                    if empty_agent(&rows[index]) {
                        rows.remove(index);
                    }
                }
            }
            user += 1;
            continue;
        }

        let owner = *agents
            .iter()
            .rev()
            .find(|&&index| trace_run(&rows[index]))
            .unwrap();
        let agents: Vec<usize> = agents.into_iter().filter(|&index| index <= owner).collect();
        let turn_runs: Vec<TurnRun> = agents
            .iter()
            .map(|&index| {
                let row = &rows[index];
                TurnRun {
                    activity: row_segments(row),
                    final_text: row.final_text.trim().to_string(),
                    duration: row.duration.clone(),
                    agent_name: row.agent_name.clone(),
                    stopped: row.stopped,
                }
            })
            .collect();
        let mut earlier_usage = (0u64, 0u64);
        let mut earlier_run_usage = RunUsage::default();
        let mut has_earlier_usage = false;
        let mut artifacts = None;
        for &index in &agents[..agents.len() - 1] {
            let row = &rows[index];
            earlier_usage.0 = earlier_usage.0.saturating_add(row.tokens_in);
            earlier_usage.1 = earlier_usage.1.saturating_add(row.tokens_out);
            if let Some(usage) = &row.run_usage {
                has_earlier_usage = true;
                earlier_run_usage.add(usage.input, usage.output, usage.cache_hit, usage.cost);
            }
            if artifacts.is_none() {
                artifacts = row.artifacts.clone();
            }
        }
        if let Some(extra) = artifacts {
            if rows[owner].artifacts.is_none() {
                rows[owner].artifacts = Some(extra);
            }
        }
        rows[owner].turn_runs = turn_runs;
        rows[owner].tokens_in = rows[owner].tokens_in.saturating_add(earlier_usage.0);
        rows[owner].tokens_out = rows[owner].tokens_out.saturating_add(earlier_usage.1);
        rows[owner].has_usage |= rows[owner].tokens_in > 0 || rows[owner].tokens_out > 0;
        if has_earlier_usage {
            let usage = rows[owner].run_usage.get_or_insert_default();
            usage.add(
                earlier_run_usage.input,
                earlier_run_usage.output,
                earlier_run_usage.cache_hit,
                earlier_run_usage.cost,
            );
        }
        rows[owner].show_trace = true;
        let duration = turn_duration(&rows[user].at, &rows[owner].at, &agents, rows)
            .or_else(|| Some(rows[owner].duration.clone()).filter(|d| !d.is_empty()))
            .unwrap_or_default();
        rows[owner].duration = duration;
        for &index in agents[..agents.len() - 1].iter().rev() {
            rows.remove(index);
        }
        user += 1;
    }
}

fn turn_duration(
    user_at: &str,
    owner_at: &str,
    agents: &[usize],
    rows: &[RowData],
) -> Option<String> {
    let mut secs = 0u64;
    for &index in agents {
        let Some(text) = rows.get(index).map(|row| row.duration.trim()) else {
            continue;
        };
        if let Some(value) = text.strip_suffix('s').and_then(|v| v.parse::<u64>().ok()) {
            secs = secs.saturating_add(value);
        }
    }
    if secs > 0 {
        return Some(format!("{secs}s"));
    }
    if let (Some(start), Some(end)) = (iso_epoch_secs(user_at), iso_epoch_secs(owner_at)) {
        let secs = (end - start).max(1) as u64;
        return Some(format!("{secs}s"));
    }
    None
}

/// Accumulated usage for one thread (`combinedTokenUsage` in `useChat.ts`):
/// totals grow from `delta kind:"usage"` frames (`input/output`,
/// `cached_tokens?`, `cost?`); `active` is the last call's input and drives
/// The context orb (`activeContextTokens = lastCall?.input || 0`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct UsageTotals {
    pub input: u64,
    pub output: u64,
    pub cache_hit: u64,
    pub cost: f64,
    pub active: u64,
    /// Per-call rows (`TokenCall`) for the stats modal. `agent` is always
    /// `"chat"` — usage deltas carry no agent name (the reference UI merges server-side
    /// rows that do); model/timestamp stamp at record time.
    pub calls: Vec<UsageCall>,
}

/// One request row (`TokenCall`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct UsageCall {
    pub agent: String,
    pub model: String,
    pub input: u64,
    pub output: u64,
    pub hits: u64,
    pub misses: u64,
    pub cost: f64,
    pub at: String,
}

impl UsageTotals {
    /// Context percent of 1M (`contextPercent`).
    pub fn context_percent(&self) -> f64 {
        ((self.active as f64 / 1_000_000.0) * 100.0).min(100.0)
    }
}

/// Live provider label (`fetchProvider` → `ProviderInfo`): `OpenCode Go`
/// when the gateway is opencode, else `provider_label || provider`. `warn`
/// mirrors the trigger's `is-warning` (no key or a provider health error).
/// The pill opens the provider/key panel.
#[derive(Debug)]
pub struct ProviderState {
    pub label: String,
    pub warn: bool,
    pub loading: bool,
    pub last_ok: f64,
    /// Start of the last attempt (success or failure) — failure must not
    /// retry every frame.
    pub last_try: f64,
    pub inbox: Option<std::sync::mpsc::Receiver<Result<ProviderState, String>>>,
}

impl Clone for ProviderState {
    fn clone(&self) -> Self {
        Self {
            label: self.label.clone(),
            warn: self.warn,
            loading: self.loading,
            last_ok: self.last_ok,
            last_try: self.last_try,
            inbox: None,
        }
    }
}

impl Default for ProviderState {
    fn default() -> Self {
        Self {
            label: "Provider".to_string(),
            warn: false,
            loading: false,
            last_ok: 0.0,
            last_try: f64::NEG_INFINITY,
            inbox: None,
        }
    }
}

impl ProviderState {
    pub fn from_json(v: &serde_json::Value) -> Self {
        let str_of = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let provider = str_of("provider");
        let label = if provider == "opencode" {
            "OpenCode Go".to_string()
        } else {
            let named = str_of("provider_label");
            if named.is_empty() {
                if provider.is_empty() {
                    "Provider".to_string()
                } else {
                    provider.clone()
                }
            } else {
                named
            }
        };
        let health = v
            .get("health")
            .and_then(|x| x.as_object())
            .and_then(|o| o.get(&provider))
            .and_then(|x| x.as_str())
            .unwrap_or("");
        Self {
            label,
            warn: !v.get("has_key").and_then(|x| x.as_bool()).unwrap_or(false)
                || !health.is_empty(),
            loading: false,
            last_ok: 0.0,
            last_try: 0.0,
            inbox: None,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn fetch(host: &str, port: u16) -> Result<Self, String> {
        let v = crate::transport::get_json(host, port, "/api/provider")?;
        Ok(Self::from_json(&v))
    }
}

/// One model entry (`GET /api/models` → `{models:[{id,name,provider}]}`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModelOption {
    pub id: String,
    pub name: String,
    /// Server-learned context window (`GET /api/models` `context`); 0 when
    /// the provider has not reported one for this model.
    pub context: u64,
}

impl ModelOption {
    pub fn from_json(v: &serde_json::Value) -> Self {
        Self {
            id: v
                .get("id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            name: v
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            context: v.get("context").and_then(|x| x.as_u64()).unwrap_or(0),
        }
    }
}

/// Fetch the model list once per thread (60s retry on failure). Returns
/// whether a result landed (so the shell commits the new dropup).
pub fn poll_models_state(s: &mut RuneTranscriptState, clock: f64) -> bool {
    let mut changed = false;
    let (msgs, _) = crate::transport::drain_results(&mut s.models_inbox);
    for msg in msgs {
        if let Ok(models) = msg {
            if s.models != models {
                s.models = models;
                changed = true;
            }
            s.models_ok = true;
        }
        s.models_loading = false;
        s.models_last_try = clock;
    }
    if s.services_auto && !s.models_loading && !s.models_ok && clock - s.models_last_try > 60.0 {
        s.models_loading = true;
        s.models_last_try = clock;
        let (tx, rx) = std::sync::mpsc::channel();
        s.models_inbox = Some(rx);
        let (host, port) = (s.api_host.clone(), s.api_port);
        #[cfg(target_arch = "wasm32")]
        wasm_bindgen_futures::spawn_local(async move {
            let result = match crate::transport::fetch_json("/api/models").await {
                Ok(v) => Ok(v
                    .get("models")
                    .and_then(|x| x.as_array())
                    .map(|a| a.iter().map(ModelOption::from_json).collect())
                    .unwrap_or_default()),
                Err(e) => Err(e),
            };
            let _ = tx.send(result);
            let _ = (host, port);
        });
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(move || {
            let result = match crate::transport::get_json(&host, port, "/api/models") {
                Ok(v) => Ok(v
                    .get("models")
                    .and_then(|x| x.as_array())
                    .map(|a| a.iter().map(ModelOption::from_json).collect())
                    .unwrap_or_default()),
                Err(e) => Err(e),
            };
            let _ = tx.send(result);
        });
    }
    changed
}

/// Refresh the provider label at most every 30s (`PromptDock` interval).
/// Failures keep the last label (the effect swallows errors).
pub fn poll_provider_state(s: &mut RuneTranscriptState, clock: f64) -> bool {
    let mut changed = false;
    if s.provider_keys.dirty {
        s.provider_keys.dirty = false;
        s.provider.warn = !s.provider_keys.has_key;
        if !s.provider_keys.label.is_empty() {
            s.provider.label = s.provider_keys.label.clone();
        }
        // Re-read `/api/provider` on the next frame instead of waiting for
        // the 30s cache to expire.
        s.provider.last_try = f64::NEG_INFINITY;
        changed = true;
    }
    let (msgs, _) = crate::transport::drain_results(&mut s.provider.inbox);
    for msg in msgs {
        if let Ok(next) = msg {
            if s.provider.label != next.label || s.provider.warn != next.warn {
                changed = true;
            }
            s.provider.label = next.label;
            s.provider.warn = next.warn;
            s.provider.last_ok = clock;
        }
        s.provider.loading = false;
        s.provider.last_try = clock;
    }
    if s.services_auto && !s.provider.loading && clock - s.provider.last_try > 30.0 {
        s.provider.loading = true;
        s.provider.last_try = clock;
        let (tx, rx) = std::sync::mpsc::channel();
        s.provider.inbox = Some(rx);
        let (host, port) = (s.api_host.clone(), s.api_port);
        #[cfg(target_arch = "wasm32")]
        wasm_bindgen_futures::spawn_local(async move {
            let result = match crate::transport::fetch_json("/api/provider").await {
                Ok(v) => Ok(ProviderState::from_json(&v)),
                Err(e) => Err(e),
            };
            let _ = tx.send(result);
            let _ = (host, port);
        });
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(move || {
            let _ = tx.send(ProviderState::fetch(&host, port));
        });
    }
    changed
}
/// Now as ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SSZ`), matching the server wire
/// shape the other time helpers parse.
pub fn now_iso() -> String {
    let secs = (crate::notes::now_millis() / 1000) as i64;
    // Days → civil date (Howard Hinnant's algorithm, inverted).
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        if m <= 2 { y + 1 } else { y },
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Markdown for a surface outside the transcript (group chat, board item
/// reports). The wrapper keeps `md_render` private while reusing its exact
/// block, code, table and task-list geometry.
pub fn render_markdown_standalone(
    key: &str,
    body: &str,
    body_ink: &'static str,
    style: rune::tok::TextStyle,
) -> rune::El {
    md_render::render_body_standalone(key, body, body_ink, style)
}

/// Markdown inside a list that owns one selection group (group chat's
/// message list): no per-message island, so a drag crosses messages.
pub fn render_markdown_in_group(
    key: &str,
    body: &str,
    body_ink: &'static str,
    style: rune::tok::TextStyle,
) -> rune::El {
    md_render::render_body_standalone_open(key, body, body_ink, style)
}

/// `02:44 PM` (`CanvasChatBubble clock()`): the browser's local 12h clock.
/// Empty in, empty out.
pub fn clock(iso: &str) -> String {
    let Some((_, _, _, h, mi)) = local_parts(iso) else {
        return String::new();
    };
    let (h12, ap) = match h {
        0 => (12, "AM"),
        1..=11 => (h, "AM"),
        12 => (12, "PM"),
        _ => (h - 12, "PM"),
    };
    format!("{h12:02}:{mi:02} {ap}")
}

/// Local calendar day key (`YYYY-MM-DD`) — the transcript's divider grouping
/// (`MessageStream.dayKey`, `Date.toDateString` in local time).
pub fn day_key(iso: &str) -> String {
    local_parts(iso)
        .map(|(y, m, d, _, _)| format!("{y:04}-{m:02}-{d:02}"))
        .unwrap_or_default()
}

/// Date divider label (`MessageStream.dayLabel`): `Today`, `Yesterday`, or
/// `Mon D` (adds the year only when it differs from today's).
pub fn day_label(iso: &str) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let Some((y, m, d, _, _)) = local_parts(iso) else {
        return String::new();
    };
    let today = local_parts_from_secs((crate::notes::now_millis() / 1000) as i64);
    if let Some((ty, tm, td, _, _)) = today {
        if (y, m, d) == (ty, tm, td) {
            return "Today".to_string();
        }
        let yesterday = days_from_civil(ty as i64, tm as i64, td as i64) - 1;
        if days_from_civil(y as i64, m as i64, d as i64) == yesterday {
            return "Yesterday".to_string();
        }
        let month = MONTHS
            .get(m.saturating_sub(1) as usize)
            .copied()
            .unwrap_or("");
        return if y == ty {
            format!("{month} {d}")
        } else {
            format!("{month} {d}, {y}")
        };
    }
    let month = MONTHS
        .get(m.saturating_sub(1) as usize)
        .copied()
        .unwrap_or("");
    format!("{month} {d}")
}

/// Parse the server's ISO stamp to UTC epoch seconds.
/// Calendar fields from a server timestamp plus whether it carried a zone.
/// Server chat stamps come in both shapes: `...Z` (UTC) and a naive
/// `2026-10-25T11:37:32.113796` that `new Date()` reads as local time.
fn iso_fields(iso: &str) -> Option<(i64, i64, i64, i64, i64, i64, bool)> {
    let digits: String = iso.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() < 12 {
        return None;
    }
    let part = |from: usize, len: usize| digits.get(from..from + len)?.parse::<i64>().ok();
    let (y, mo, d) = (part(0, 4)?, part(4, 2)?, part(6, 2)?);
    let (h, mi) = (part(8, 2)?, part(10, 2)?);
    let s = if digits.len() >= 14 { part(12, 2)? } else { 0 };
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 60 {
        return None;
    }
    let has_zone = iso.trim_end().ends_with('Z')
        || iso
            .chars()
            .skip(10)
            .any(|c| c == '+' || (c == '-' && iso.chars().filter(|x| *x == '-').count() > 2));
    Some((y, mo, d, h, mi, s, !has_zone))
}

/// Parse a server stamp to UTC epoch seconds. Naive stamps are read as the
/// browser reads them: local wall time.
pub(crate) fn iso_epoch_secs(iso: &str) -> Option<i64> {
    let (y, mo, d, h, mi, s, naive) = iso_fields(iso)?;
    if naive {
        return naive_local_epoch(y, mo, d, h, mi, s);
    }
    Some(days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + s)
}

/// Local wall-clock fields → UTC epoch. `None`/fallback stays UTC when the
/// platform has no zone API.
#[cfg(target_arch = "wasm32")]
fn naive_local_epoch(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<i64> {
    let date = js_sys::Date::new_with_year_month_day_hr_min_sec(
        y as u32,
        (mo - 1) as i32,
        d as i32,
        h as i32,
        mi as i32,
        s as i32,
    );
    let ms = date.get_time();
    if ms.is_nan() {
        return None;
    }
    Some((ms / 1000.0) as i64)
}

#[cfg(all(not(target_arch = "wasm32"), windows))]
fn naive_local_epoch(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<i64> {
    #[repr(C)]
    #[derive(Default)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn TzSpecificLocalTimeToSystemTime(
            tz: *const core::ffi::c_void,
            local: *const SystemTime,
            utc: *mut SystemTime,
        ) -> i32;
        fn SystemTimeToFileTime(st: *const SystemTime, ft: *mut u64) -> i32;
    }
    const EPOCH_AS_FILETIME: i64 = 11_644_473_600;
    let local = SystemTime {
        year: y as u16,
        month: mo as u16,
        day: d as u16,
        hour: h as u16,
        minute: mi as u16,
        second: s as u16,
        ..SystemTime::default()
    };
    let mut utc = SystemTime::default();
    // SAFETY: plain Win32 structs with valid pointers for the call duration.
    if unsafe { TzSpecificLocalTimeToSystemTime(core::ptr::null(), &local, &mut utc) } == 0 {
        return None;
    }
    let mut ft = 0u64;
    if unsafe { SystemTimeToFileTime(&utc, &mut ft) } == 0 {
        return None;
    }
    Some((ft / 10_000_000) as i64 - EPOCH_AS_FILETIME)
}

#[cfg(all(not(target_arch = "wasm32"), not(windows)))]
fn naive_local_epoch(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<i64> {
    Some(days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + s)
}

/// Days since 1970-01-01 (Howard Hinnant's `days_from_civil`).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

#[cfg(all(not(target_arch = "wasm32"), not(windows)))]
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    ((y + i64::from(m <= 2)) as i32, m as u32, d as u32)
}

/// Local calendar fields for a UTC epoch (year, month, day, hour, minute).
#[cfg(target_arch = "wasm32")]
fn local_parts_from_secs(secs: i64) -> Option<(i32, u32, u32, u32, u32)> {
    let date = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64((secs * 1000) as f64));
    Some((
        date.get_full_year() as i32,
        date.get_month() + 1,
        date.get_date(),
        date.get_hours(),
        date.get_minutes(),
    ))
}

/// Windows local time (`SystemTimeToTzSpecificLocalTime`), DST-correct.
#[cfg(all(not(target_arch = "wasm32"), windows))]
fn local_parts_from_secs(secs: i64) -> Option<(i32, u32, u32, u32, u32)> {
    #[repr(C)]
    #[derive(Default)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn FileTimeToSystemTime(ft: *const u64, st: *mut SystemTime) -> i32;
        fn SystemTimeToTzSpecificLocalTime(
            tz: *const core::ffi::c_void,
            utc: *const SystemTime,
            local: *mut SystemTime,
        ) -> i32;
    }
    const EPOCH_AS_FILETIME: i64 = 11_644_473_600;
    let ft = ((secs + EPOCH_AS_FILETIME) as u128 * 10_000_000) as u64;
    let mut utc = SystemTime::default();
    let mut local = SystemTime::default();
    // SAFETY: plain Win32 structs with valid pointers for the call duration.
    let ok = unsafe { FileTimeToSystemTime(&ft, &mut utc) };
    if ok == 0 {
        return None;
    }
    let ok = unsafe { SystemTimeToTzSpecificLocalTime(core::ptr::null(), &utc, &mut local) };
    if ok == 0 {
        return None;
    }
    Some((
        local.year as i32,
        local.month as u32,
        local.day as u32,
        local.hour as u32,
        local.minute as u32,
    ))
}

/// Non-Windows native fallback: UTC (the browser and Windows builds carry
/// The real local zone).
#[cfg(all(not(target_arch = "wasm32"), not(windows)))]
fn local_parts_from_secs(secs: i64) -> Option<(i32, u32, u32, u32, u32)> {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    Some((y, m, d, (rem / 3600) as u32, ((rem % 3600) / 60) as u32))
}

fn local_parts(iso: &str) -> Option<(i32, u32, u32, u32, u32)> {
    let (y, mo, d, h, mi, _, naive) = iso_fields(iso)?;
    if naive {
        return Some((y as i32, mo as u32, d as u32, h as u32, mi as u32));
    }
    local_parts_from_secs(iso_epoch_secs(iso)?)
}

/// Session-keyed subagent drill (`SubagentSessionView`): the child chat a
/// delegation step spawned. Rune builds it like `collapsible`: a trigger row
/// (the delegation card, role=button) opens conditional content below — the
/// drill surface replaces the transcript body, no height animation.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SubagentDrill {
    pub child_id: String,
    pub label: String,
    /// Workspace the child lives in (hint resolved at open; falls back to the
    /// parent thread's workspace, like `workspaceFallback`).
    pub workspace_id: String,
    /// Parent chat title for the breadcrumb (`parentTitle`).
    pub parent_title: String,
    /// Child history as transcript rows (same `RowData` as the main body, so
    /// bubbles/timelines render with identical visuals).
    pub rows: Vec<RowData>,
    pub loading: bool,
    pub error: Option<String>,
    /// When the drill opened (`clock::now_millis`), for the status bar's
    /// elapsed time. A child that was already done shows its reply duration.
    pub started_ms: u64,
    /// Live child run state from opencode-rune `running_subagents` logic:
    /// true while the child session or anything below it runs. Derived from
    /// `/api/runs/active?chat_id=` + agent store status, not from row count.
    pub child_running: bool,
    /// Last known agent store status (`running`, `completed`, `failed`, ...).
    pub child_status: String,
    /// Last status poll time, to throttle to ~2.5s like `RUN_POLL_MS`.
    pub last_status_poll_ms: u64,
    /// Last message re-fetch time, to stream child output while open.
    pub last_rows_poll_ms: u64,
}

impl SubagentDrill {
    pub fn key(&self) -> String {
        format!("{}:{}", self.workspace_id, self.child_id)
    }
}

/// Live-follow state for one background shell (`shell_follow` in the
/// canonical host): output paged in by cursor, plus its running flag.
#[derive(Debug, Clone, Default)]
pub struct ShellFollow {
    pub output: String,
    pub cursor: u64,
    pub running: bool,
}

/// Each row's drawn rect, by row key.
type RowRects =
    std::rc::Rc<std::cell::RefCell<std::collections::HashMap<String, rune::Live<[f32; 4]>>>>;

/// Where one thread's timeline was last read, so switching away and back
/// lands on the same row instead of snapping to the newest message.
///
/// Mirrors opencode-rune's `recall.rs`: the viewport and each row publish their
/// drawn rect through `El::drawn_rect_into`; `on_visible_rows` records which
/// rows the frame showed; the place is the first visible row and how far below
/// the viewport's top it sat. A restore is handed to `Tx::scroll_key_to` on the
/// next poll, which lands the row even when the virtual list has not mounted it.
pub struct ScrollPlace {
    /// The transcript viewport's drawn rect.
    pub viewport: rune::Live<[f32; 4]>,
    /// Each row's drawn rect, by row key.
    pub rows: RowRects,
    /// Keys of the rows the last frame showed, in order.
    pub visible: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    /// The viewport is at (or within a point of) its bottom. `at_end_live`
    /// is written by `on_scroll_offset` on every frame; `at_end` is the copy
    /// the place reader uses after the visible-range report.
    pub at_end: bool,
    /// 1 at the bottom, 0 otherwise; the paint-only scroll callback's copy.
    pub at_end_live: rune::Live<f32>,
    /// The place read before the thread was last hidden.
    pub last: Option<(String, f32)>,
    /// A place waiting for the next poll to land.
    pub restore: Option<(String, f32)>,
    /// A place is landing: the viewport must not stick to the bottom until
    /// the reader reaches it again.
    pub restoring: bool,
}

impl Default for ScrollPlace {
    fn default() -> Self {
        Self {
            viewport: rune::Live::new([0.0; 4]),
            rows: std::rc::Rc::new(std::cell::RefCell::new(std::collections::HashMap::new())),
            visible: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
            at_end: true,
            at_end_live: rune::Live::new(1.0),
            last: None,
            restore: None,
            restoring: false,
        }
    }
}

impl Clone for ScrollPlace {
    fn clone(&self) -> Self {
        let rows = self
            .rows
            .borrow()
            .iter()
            .map(|(key, rect)| (key.clone(), rune::Live::new(rect.get())))
            .collect();
        Self {
            viewport: rune::Live::new(self.viewport.get()),
            rows: std::rc::Rc::new(std::cell::RefCell::new(rows)),
            visible: std::rc::Rc::new(std::cell::RefCell::new(self.visible.borrow().clone())),
            at_end: self.at_end,
            at_end_live: rune::Live::new(self.at_end_live.get()),
            last: self.last.clone(),
            restore: self.restore.clone(),
            restoring: self.restoring,
        }
    }
}

impl std::fmt::Debug for ScrollPlace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScrollPlace")
            .field("at_end", &self.at_end)
            .field("at_end_live", &self.at_end_live.get())
            .field("last", &self.last)
            .field("restore", &self.restore)
            .field("restoring", &self.restoring)
            .field("visible", &self.visible.borrow().len())
            .finish()
    }
}

impl ScrollPlace {
    /// The stable live rect for row `key`; a row that mounts again reuses it.
    pub fn row(&self, key: &str) -> rune::Live<[f32; 4]> {
        let mut rows = self.rows.borrow_mut();
        rows.entry(key.to_string())
            .or_insert_with(|| rune::Live::new([0.0; 4]))
            .clone()
    }

    /// Record the rows the frame showed. The visible list changes only when
    /// the window does, so a scroll that keeps the same rows allocates nothing.
    pub fn shown<'a>(&self, keys: impl Iterator<Item = &'a str> + Clone) {
        let mut visible = self.visible.borrow_mut();
        if visible.iter().map(String::as_str).eq(keys.clone()) {
            return;
        }
        visible.clear();
        visible.extend(keys.map(str::to_owned));
    }

    /// The first row showing under the viewport's top and how far below that
    /// top it starts. `None` while the thread follows its end.
    pub fn place(&self) -> Option<(String, f32)> {
        if self.at_end {
            return None;
        }
        let [_, top, _, h] = self.viewport.get();
        if h <= 0.0 {
            return None;
        }
        let rows = self.rows.borrow();
        self.visible.borrow().iter().find_map(|key| {
            let [_, y, _, rh] = rows.get(key)?.get();
            (rh > 0.0 && y + rh > top + 0.5).then(|| (key.clone(), y - top))
        })
    }

    /// Remember where the reader is; called after each visible-range report.
    pub fn capture(&mut self) {
        // A scroll that left the end wins; never force `at_end` back on from
        // a stale live value. `on_at_bottom_if` is the authority for true.
        if self.at_end_live.get() <= 0.5 {
            self.at_end = false;
        }
        self.last = self.place();
    }

    /// Ask the next poll to land the saved place.
    pub fn request_restore(&mut self) {
        self.restore = self.last.clone();
        self.restoring = self.restore.is_some();
    }

    /// Take the pending place for `Tx::scroll_key_to`.
    pub fn take_restore(&mut self) -> Option<(String, f32)> {
        self.restore.take()
    }
}

/// Undo state for one artifact panel (`ArtifactSummary` undo pill):
/// The reference UI's `undoState` (`idle` is the map's absence).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ArtifactUndo {
    #[default]
    Working,
    Undone,
    Conflict,
    Failed,
}

pub struct RuneTranscriptState {
    pub title: String,
    pub rows: Vec<RowData>,
    pub edit: TextEdit,
    pub model: String,
    pub live: bool,
    pub api_host: String,
    pub api_port: u16,
    /// Chat id used by `POST /api/chats/{id}/run` and `POST /api/abort` —
    /// mirrors the reference UI `chat.id` the run command and `abortRun` both use
    /// carry. Empty until the first send stages one.
    pub chat_id: String,
    /// Real workspace id (`_general`, `_personal`, or a project id).
    pub workspace_id: String,
    /// `chat_id` names a chat that exists server-side. Canvas-opened chats
    /// start true; the home thread creates one before its first send.
    pub chat_ready: bool,
    /// Monotonic start of the active run (duration uses `Math.round(ms/1000)`).
    pub run_started_ms: Option<f64>,
    /// Abort requested: deltas are ignored until the terminal frame.
    pub aborting: bool,
    /// Completed/partial messages waiting for the ChatStore writer.
    pub pending_saves: Vec<crate::chats::ChatSave>,
    /// Refresh this chat after an aborted turn settles.
    pub refresh_chat: Option<(String, String)>,
    /// Jump-to-latest pill opacity (`on_scroll_offset` writes it live).
    pub scroll_pill: rune::Live<f32>,
    /// Per-element hover tracks for this thread (image zoom, send scale,
    /// provider/model borders). `Live` binding keeps hover out of rebuilds.
    pub hover: crate::motion::HoverSet,
    /// Sticky notes for this thread (chat scope, like `ChatView.tsx`).
    pub notes: crate::notes::NotesState,
    /// Pending `ask_user_question` batch + inline panel state. While a batch
    /// for this chat is visible the panel replaces the prompt dock.
    pub ask: crate::ask::AskState,
    /// Run target (`PromptDock runTarget`, persisted per chat — here per
    /// thread, the session's lifetime). `"local"` default; `"cloud"` only
    /// changes where the NEXT prompt is marked to go — the transfer itself
    /// lands next, same as the reference UI, so sends behave identically either way.
    pub run_target: String,
    /// Usage totals for the orb + popover (`combinedTokenUsage`). Live runs
    /// accumulate from `delta kind:"usage"`; loaded history rebuilds from the
    /// rows' persisted `metadata.usage` (see `sync_usage_from_rows`).
    pub usage: UsageTotals,
    /// Hovered user-turn tick in the conversation rail.
    pub rail_hover: Option<usize>,
    /// Usage popover open (tap the orb; the reference UI hovers — tap is the honest
    /// native equivalent, no hover targeting headlessly).
    pub usage_open: bool,
    /// Usage stats modal open (`TokenStatsModal`, per thread).
    pub stats_open: bool,
    /// Agents & providers modal state (per thread — the pill lives in every
    /// dock, so every thread owns its modal).
    pub agent_config: crate::agent_config::AgentConfigState,
    /// Provider panel: masked OpenCode Go keys + the active key's allowance.
    pub provider_keys: crate::provider_keys::ProviderKeysState,
    /// Model options (`GET /api/models` → `{models:[{id,name}]}`), fetched
    /// once per thread lifetime (the reference UI fetches on mount; 60s retry keeps a
    /// cold start honest).
    pub models: Vec<ModelOption>,
    pub models_loading: bool,
    pub models_ok: bool,
    pub models_last_try: f64,
    /// Model dropup open (`provider-menu`).
    pub model_open: bool,
    pub models_inbox: Option<std::sync::mpsc::Receiver<Result<Vec<ModelOption>, String>>>,
    /// Live provider pill (`fetchProvider`, 30s refresh).
    pub provider: ProviderState,
    /// Background status fetches (`/api/provider`, `/api/models`) run only in
    /// The real app entry; unit tests and headless scenes stay offline.
    pub services_auto: bool,
    /// Settings modal data + visibility (global in the shell; this thread
    /// owns the standalone transcript scene's copy).
    pub settings: crate::settings::SettingsState,
    /// Inline audio players for this thread's attachments. Clones share the
    /// mixer, so a virtual row can unmount without stopping playback.
    pub audio: crate::audio::AudioEngine,
    /// Mic capture bus (levels, notes, stop flag, inbox).
    pub voice: crate::voice::VoiceBus,
    /// Frames streamed from the run thread, drained by the `poll` hook.
    /// `None` on clone: a copied state never inherits a live socket.
    pub inbox: Option<std::sync::mpsc::Receiver<crate::stream::SseFrame>>,
    /// The key of the code block whose copy button shows the Check state.
    pub copied_code: Option<String>,
    /// When that copy happened (`clock::now_millis`), cleared after the reference UI's
    /// 1.8s. Milliseconds, not `Instant`: wasm has no clock behind `Instant`.
    pub copied_at: Option<u64>,
    /// Diff blocks whose "Show all N lines" button has been pressed.
    pub expanded_diffs: std::collections::HashSet<String>,
    /// Artifact panels whose file list is expanded past the first three
    /// (`Show N more files`, Rune `collapsible` rule: conditional content,
    /// no height animation).
    pub expanded_artifacts: std::collections::HashSet<String>,
    /// Compaction dividers whose summary is expanded (upstream quiet
    /// compaction disclosure, keyed `cmp-<message id>`).
    pub expanded_compactions: std::collections::HashSet<String>,
    /// Row key whose Review modal is open (`artifact-review-*` layer).
    pub artifact_review: Option<String>,
    /// Undo pill per artifact row (`run_id` runs only; the reference UI disables the
    /// pill otherwise). Absence is `idle`.
    pub artifact_undo: std::collections::HashMap<String, ArtifactUndo>,
    /// In-flight `POST /runs/{id}/undo` (`(row_key, Ok(status)|Err)`).
    /// `None` on clone: a copied state never inherits a live request.
    pub artifact_undo_inbox: Option<std::sync::mpsc::Receiver<(String, Result<String, String>)>>,
    /// Row keys whose copy button is showing the reference UI's 1.5s Check state
    /// (`clock::now_millis` timestamps).
    pub copied_messages: std::collections::HashMap<String, u64>,
    /// User rows armed for the two-step rewind (3.2s, like `rewindArmed`).
    pub rewind_armed: std::collections::HashMap<String, u64>,
    /// Blocking `/rewind` + history fetch running for this thread.
    pub rewind_inbox: Option<std::sync::mpsc::Receiver<Result<RewindOk, String>>>,
    /// Blocking `/fork` running for this thread (message key).
    pub fork_busy: Option<String>,
    /// Last fork failure, shown in the session-history sheet.
    pub fork_error: Option<String>,
    /// A finished fork the shell opens on its next poll.
    pub fork_open: Option<crate::session_history::ForkOk>,
    /// In-flight fork request. `None` on clone.
    pub fork_inbox:
        Option<std::sync::mpsc::Receiver<Result<crate::session_history::ForkOk, String>>>,
    /// Prompts queued behind the active run (`/api/inbox`) and the composer's
    /// steer request.
    pub queue: crate::session_history::SessionQueue,
    /// Composer deck: local picks (`id` empty) and restored uploads.
    pub draft_attachments: Vec<ChatAttachment>,
    /// Amber line under the input (`20 MB`/`8 files`/picker failures).
    pub attachments_error: Option<String>,
    /// A file drag hovers the dock (`.prompt-dock.is-dragging`).
    pub attachments_dragging: bool,
    /// Full-viewport image preview (`message-lightbox`).
    pub attachment_preview: Option<ChatAttachment>,
    /// Full-window Office/text attachment preview and its request.
    pub document: crate::document_preview::AttachmentDocumentState,
    /// Session-keyed drill view (`SubagentSessionView`): `Some` replaces the
    /// transcript body with the child chat + back header.
    pub active_subagent: Option<SubagentDrill>,
    /// In-flight child history fetch (`GET …/chats/{child}`).
    /// `None` on clone: a copied state never inherits a live fetch.
    pub drill_inbox: Option<std::sync::mpsc::Receiver<Result<Vec<ChatMsgRow>, String>>>,
    /// Key the in-flight drill fetch was started for (`workspace:chat`).
    /// Stale arrivals are dropped, like the rewind race guard.
    pub drill_key: Option<String>,
    /// Live child run states for delegation cards, ported from opencode-rune
    /// `running_subagents`: `child_chat_id -> (running, status)`. Polled via
    /// `/api/workspaces/{ws}/chats/{parent}/subagents` + `/api/runs/active`.
    /// Concept only — Stark keeps its own durable agents backend.
    pub child_runs: std::collections::HashMap<String, (bool, String)>,
    /// Ask the shell to refresh the sidebar after create/rewind.
    pub refresh_list: bool,
    /// `chat` SSE frame landed: the shell rekeys a `chat:local:*` card to the
    /// server id (`workspace`, `chat`).
    pub pending_rekey: Option<(String, String)>,
    /// Row keys that have already settled. A settled history page marks every
    /// row here when it lands, so scrolling back through it never replays the
    /// CSS entrance; rows a live run appends stay unseen until they show. The
    /// virtual list unmounts rows outside its window, and the set keeps those
    /// remounts from animating again. The reference UI animates a message once,
    /// on arrival, and never again.
    pub seen_rows: std::collections::HashSet<String>,
    /// Where this thread was last read. Canvas tab switches restore it so a
    /// long chat opens where it was left, not at the newest message.
    pub scroll_place: ScrollPlace,
    /// The open image preview's zoom/pan. A new preview resets it; clones get
    /// their own so a snapshot can never move the live image.
    pub image_zoom: rune_kit::ImageZoom,
    /// Bumped whenever code-copy or diff-expand state changes. Markdown bodies
    /// are memoized on this, so a check icon or an expanded diff rebuilds the
    /// block without rebuilding every other message body.
    pub body_rev: u64,
    /// Canonical OpenCode transcript cache (`docs/ui-parity-ledger.md`): the
    /// bridged `opencode_kit::model::Transcript` for `rows`, rebuilt only
    /// when the rows fingerprint changes. `RefCell` because the canonical
    /// host reads it through `&self` (`session_view::TimelineHost`).
    pub canonical_cache: std::cell::RefCell<Option<crate::transcript_bridge::CanonicalCache>>,
    /// Knob table for the canonical timeline (`session_view::TimelineHost::knobs`).
    pub canonical_knobs: rune_knobs::Knobs,
    /// Per-window canonical timeline state (disclosures, copied, working,
    /// media, line-reveal, jump ends, math) for the standalone host; the
    /// shell host delegates to its own `ViewState` instead.
    pub canonical_view: session_view::ViewState,
    /// Drawn popup state for the canonical user menu (`PopupHost`).
    pub popup: opencode_ui::popup::Popup<RuneTranscriptState>,
    /// Background-shell follow cache (shell id -> paged output + running),
    /// refreshed by `poll_shell_follow` for the canonical console follow.
    pub shell_follow: std::collections::HashMap<String, ShellFollow>,
    /// Canonical inbox mirror of `queue.items` (pending steer/queue rows
    /// render in-timeline); rebuilt by `sync_canonical_inbox` on change.
    pub canonical_inbox: Option<opencode_kit::model::Inbox>,
    /// Signature of the queue items the mirror was built from.
    pub inbox_sig: Vec<(String, String, String)>,
    /// Wall-clock seconds of the last shell-follow fetch (poll throttle).
    pub shell_fetched_at: f64,
    /// Server `full_codemode` flag (`/api/experimental/flag`), fetched once
    /// by the shell-follow poll; `None` while loading (canonical default).
    pub full_codemode: Option<bool>,
    /// Pending backend permission asks in FIFO order (canonical
    /// `Pending::Permission`s; the canonical permission dock owns the
    /// prompt dock while non-empty); refreshed by `poll_permission_ask`.
    pub permission_pending: Vec<opencode_kit::model::Pending>,
    /// Wall-clock seconds of the last permission-list fetch (poll throttle).
    pub permission_fetched_at: f64,
    /// Wasm permission-list fetch channel (native polls synchronously).
    #[allow(dead_code)] // read only by the wasm poll path
    pub permission_inbox:
        Option<std::sync::mpsc::Receiver<Result<Vec<opencode_kit::model::Pending>, String>>>,
    /// Synthetic child thread backing the canonical drill timeline
    /// (rows mirrored from the open drill; see `sync_drill_canonical`).
    pub drill_canonical: std::cell::RefCell<Option<Box<RuneTranscriptState>>>,
    /// Signature of the rows the synthetic drill thread was synced from.
    pub drill_canonical_sig: std::cell::Cell<u64>,
    /// Canonical dock state for this thread (question picks/typed/custom,
    /// permission FIFO pin, arrival guard) — `session_view::dock::Dock`,
    /// the same state the reference app keeps in its window slot.
    pub dock: session_view::dock::Dock,
    /// Canonical session-Find state for standalone windows
    /// (`opencode-feature-find`); the shell window keeps its own on
    /// `ShellState` (one Find per window, like the reference slot).
    pub canonical_find: opencode_feature_find::Find,
    /// Owned bridged transcript for `FindHost::transcript` (rebuilt when
    /// the bridge fingerprint moves; see `sync_find_transcript`).
    pub find_transcript: Option<opencode_kit::model::Transcript>,
    /// Bridge fingerprint `find_transcript` was built from.
    pub find_transcript_fp: u64,
    /// Canonical todo-panel open flag (standalone window; the shell
    /// window keeps its own on `ShellState`).
    pub todo_open: bool,
    /// Canonical todo completion-fill animation state.
    pub todo_ticks: opencode_feature_timeline_extras::todos::Ticks,
}

impl std::fmt::Debug for RuneTranscriptState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuneTranscriptState")
            .field("title", &self.title)
            .field("rows", &self.rows)
            .field("edit", &self.edit.text)
            .field("model", &self.model)
            .field("live", &self.live)
            .field("api_host", &self.api_host)
            .field("api_port", &self.api_port)
            .field("chat_id", &self.chat_id)
            .field("workspace_id", &self.workspace_id)
            .field("chat_ready", &self.chat_ready)
            .field("aborting", &self.aborting)
            .field("notes", &self.notes.notes.len())
            .field("ask", &self.ask)
            .field("run_target", &self.run_target)
            .field("usage", &self.usage)
            .field("models", &self.models.len())
            .field("settings", &self.settings)
            .field("voice", &self.voice)
            .field("inbox", &self.inbox.is_some())
            .field("copied_code", &self.copied_code)
            .field("expanded_diffs", &self.expanded_diffs.len())
            .field("expanded_artifacts", &self.expanded_artifacts.len())
            .field("expanded_compactions", &self.expanded_compactions.len())
            .field("artifact_review", &self.artifact_review)
            .field("artifact_undo", &self.artifact_undo.len())
            .field("artifact_undo_inbox", &self.artifact_undo_inbox.is_some())
            .field("copied_messages", &self.copied_messages.len())
            .field("rewind_armed", &self.rewind_armed.len())
            .field("rewind_inbox", &self.rewind_inbox.is_some())
            .field("fork_busy", &self.fork_busy)
            .field("fork_error", &self.fork_error)
            .field("fork_open", &self.fork_open.is_some())
            .field("fork_inbox", &self.fork_inbox.is_some())
            .field("queue", &self.queue)
            .field("active_subagent", &self.active_subagent)
            .field("drill_inbox", &self.drill_inbox.is_some())
            .field("draft_attachments", &self.draft_attachments.len())
            .field("attachment_preview", &self.attachment_preview.is_some())
            .field("document", &self.document)
            .field("seen_rows", &self.seen_rows.len())
            .field("scroll_place", &self.scroll_place)
            .field("image_zoomed", &self.image_zoom.zoomed())
            .finish()
    }
}

impl Clone for RuneTranscriptState {
    fn clone(&self) -> Self {
        Self {
            title: self.title.clone(),
            rows: self.rows.clone(),
            edit: self.edit.clone(),
            model: self.model.clone(),
            live: self.live,
            api_host: self.api_host.clone(),
            api_port: self.api_port,
            chat_id: self.chat_id.clone(),
            workspace_id: self.workspace_id.clone(),
            chat_ready: self.chat_ready,
            run_started_ms: self.run_started_ms,
            aborting: self.aborting,
            pending_saves: Vec::new(),
            refresh_chat: self.refresh_chat.clone(),
            scroll_pill: self.scroll_pill.clone(),
            hover: crate::motion::HoverSet::default(),
            notes: self.notes.clone(),
            ask: self.ask.clone(),
            run_target: self.run_target.clone(),
            usage: self.usage.clone(),
            rail_hover: self.rail_hover,
            usage_open: self.usage_open,
            stats_open: self.stats_open,
            agent_config: self.agent_config.clone(),
            provider_keys: self.provider_keys.clone(),
            models: self.models.clone(),
            models_loading: self.models_loading,
            models_ok: self.models_ok,
            models_last_try: self.models_last_try,
            model_open: self.model_open,
            models_inbox: None,
            provider: ProviderState {
                label: self.provider.label.clone(),
                warn: self.provider.warn,
                loading: self.provider.loading,
                last_ok: self.provider.last_ok,
                last_try: self.provider.last_try,
                inbox: None,
            },
            services_auto: self.services_auto,
            settings: self.settings.clone(),
            audio: self.audio.clone(),
            voice: self.voice.clone(),
            inbox: None,
            copied_code: self.copied_code.clone(),
            copied_at: self.copied_at,
            expanded_diffs: self.expanded_diffs.clone(),
            expanded_artifacts: self.expanded_artifacts.clone(),
            expanded_compactions: self.expanded_compactions.clone(),
            artifact_review: self.artifact_review.clone(),
            artifact_undo: self.artifact_undo.clone(),
            artifact_undo_inbox: None,
            copied_messages: self.copied_messages.clone(),
            rewind_armed: self.rewind_armed.clone(),
            rewind_inbox: None,
            fork_busy: self.fork_busy.clone(),
            fork_error: self.fork_error.clone(),
            fork_open: self.fork_open.clone(),
            fork_inbox: None,
            queue: self.queue.clone(),
            active_subagent: self.active_subagent.clone(),
            drill_inbox: None,
            drill_key: self.drill_key.clone(),
            child_runs: self.child_runs.clone(),
            draft_attachments: self.draft_attachments.clone(),
            attachments_error: self.attachments_error.clone(),
            attachments_dragging: false,
            attachment_preview: None,
            document: self.document.clone(),
            refresh_list: self.refresh_list,
            pending_rekey: self.pending_rekey.clone(),
            seen_rows: self.seen_rows.clone(),
            scroll_place: self.scroll_place.clone(),
            image_zoom: rune_kit::ImageZoom::new(),
            body_rev: self.body_rev,
            canonical_cache: std::cell::RefCell::new(self.canonical_cache.borrow().clone()),
            canonical_knobs: self.canonical_knobs.clone(),
            canonical_view: session_view::ViewState::default(),
            popup: Default::default(),
            shell_follow: std::collections::HashMap::new(),
            shell_fetched_at: 0.0,
            full_codemode: self.full_codemode,
            permission_pending: self.permission_pending.clone(),
            permission_fetched_at: 0.0,
            permission_inbox: None,
            drill_canonical: std::cell::RefCell::new(None),
            drill_canonical_sig: std::cell::Cell::new(0),
            dock: session_view::dock::Dock::default(),
            canonical_find: opencode_feature_find::Find::default(),
            find_transcript: None,
            find_transcript_fp: 0,
            todo_open: false,
            todo_ticks: opencode_feature_timeline_extras::todos::Ticks::default(),
            canonical_inbox: None,
            inbox_sig: Vec::new(),
        }
    }
}

pub const DEFAULT_API_HOST: &str = "127.0.0.1";
pub const DEFAULT_API_PORT: u16 = 8124;

/// The active backend selected by the server switcher. It overrides the env
/// defaults for every call site that talks to "the server": chats, runs,
/// presence, voice, terminal and the browser pane.
static API_ENDPOINT: std::sync::OnceLock<std::sync::RwLock<Option<(String, u16)>>> =
    std::sync::OnceLock::new();

fn endpoint_override() -> Option<(String, u16)> {
    API_ENDPOINT
        .get()
        .and_then(|lock| lock.read().ok().and_then(|guard| guard.clone()))
}

/// Switch every default endpoint. Hosts are trimmed; an empty host keeps
/// loopback. Existing threads are updated by `shell::apply_server`.
pub fn set_api_endpoint(host: &str, port: u16) {
    let host = host.trim();
    let host = if host.is_empty() {
        DEFAULT_API_HOST.to_string()
    } else {
        host.to_string()
    };
    let lock = API_ENDPOINT.get_or_init(|| std::sync::RwLock::new(None));
    if let Ok(mut guard) = lock.write() {
        *guard = Some((host, port));
    }
}

pub fn api_host() -> String {
    endpoint_override()
        .map(|(host, _)| host)
        .or_else(|| {
            std::env::var("STARK_API_HOST")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_API_HOST.to_string())
}

/// The port every client uses. The switcher override wins; `STARK_API_PORT`
/// lets a dev build point at a fixture server without stopping the live one.
pub fn api_port() -> u16 {
    endpoint_override()
        .map(|(_, port)| port)
        .or_else(|| {
            std::env::var("STARK_API_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(DEFAULT_API_PORT)
}

impl RuneTranscriptState {
    /// A settled history page is already "seen": its rows landed before this
    /// view, so scrolling to them must not replay the entrance. Only rows a
    /// live run appends after this point stay unseen and animate in once.
    pub fn mark_history_seen(&mut self) {
        self.seen_rows = self.rows.iter().map(|row| row.key.clone()).collect();
    }

    /// A fresh, empty home thread: the always-mounted `HouseChat` card for an
    /// account with no chats. Same chrome as `screenshot`, no rows and no run.
    pub fn empty_home() -> Self {
        Self::new_empty()
    }

    /// Production empty thread. No fake rows, no seeded run: the real app
    /// must never show demo content. (`screenshot()` stays snap/test-only.)
    pub fn new_empty() -> Self {
        Self {
            title: "New Chat".to_string(),
            rows: Vec::new(),
            edit: TextEdit::new(""),
            model: "Automatic Fallback".to_string(),
            live: false,
            api_host: api_host(),
            api_port: api_port(),
            chat_id: crate::notes::mint_id("rune"),
            workspace_id: "ws-harness".to_string(),
            chat_ready: false,
            run_started_ms: None,
            aborting: false,
            pending_saves: Vec::new(),
            refresh_chat: None,
            scroll_pill: rune::Live::new(0.0),
            hover: crate::motion::HoverSet::default(),
            notes: crate::notes::NotesState::default(),
            ask: crate::ask::AskState::default(),
            run_target: "local".to_string(),
            usage: UsageTotals::default(),
            rail_hover: None,
            usage_open: false,
            stats_open: false,
            agent_config: crate::agent_config::AgentConfigState::default(),
            provider_keys: crate::provider_keys::ProviderKeysState::default(),
            models: Vec::new(),
            models_loading: false,
            models_ok: false,
            models_last_try: f64::NEG_INFINITY,
            model_open: false,
            models_inbox: None,
            provider: ProviderState::default(),
            services_auto: false,
            settings: crate::settings::SettingsState::default(),
            audio: crate::audio::AudioEngine::new(),
            voice: crate::voice::VoiceBus::default(),
            inbox: None,
            copied_code: None,
            copied_at: None,
            expanded_diffs: std::collections::HashSet::new(),
            expanded_artifacts: std::collections::HashSet::new(),
            expanded_compactions: std::collections::HashSet::new(),
            artifact_review: None,
            artifact_undo: std::collections::HashMap::new(),
            artifact_undo_inbox: None,
            copied_messages: std::collections::HashMap::new(),
            rewind_armed: std::collections::HashMap::new(),
            rewind_inbox: None,
            fork_busy: None,
            fork_error: None,
            fork_open: None,
            fork_inbox: None,
            queue: crate::session_history::SessionQueue::default(),
            active_subagent: None,
            drill_inbox: None,
            drill_key: None,
            child_runs: std::collections::HashMap::new(),
            draft_attachments: Vec::new(),
            attachments_error: None,
            attachments_dragging: false,
            attachment_preview: None,
            document: crate::document_preview::AttachmentDocumentState::default(),
            refresh_list: false,
            pending_rekey: None,
            seen_rows: std::collections::HashSet::new(),
            scroll_place: ScrollPlace::default(),
            image_zoom: rune_kit::ImageZoom::new(),
            body_rev: 0,
            canonical_cache: std::cell::RefCell::new(None),
            canonical_knobs: rune_knobs::Knobs::default(),
            canonical_view: session_view::ViewState::default(),
            popup: Default::default(),
            shell_follow: std::collections::HashMap::new(),
            shell_fetched_at: 0.0,
            full_codemode: None,
            permission_pending: Vec::new(),
            permission_fetched_at: 0.0,
            permission_inbox: None,
            drill_canonical: std::cell::RefCell::new(None),
            drill_canonical_sig: std::cell::Cell::new(0),
            dock: session_view::dock::Dock::default(),
            canonical_find: opencode_feature_find::Find::default(),
            find_transcript: None,
            find_transcript_fp: 0,
            todo_open: false,
            todo_ticks: opencode_feature_timeline_extras::todos::Ticks::default(),
            canonical_inbox: None,
            inbox_sig: Vec::new(),
        }
    }

    /// Screenshot scene (snap/test fixtures only): mirrors
    /// `AppState::default` card-4 (the running chat). Never used as a
    /// production default; `new_empty()` is.
    #[cfg(any(test, feature = "rune-snap"))]
    pub fn screenshot() -> Self {
        Self {
            title: "New Chat".to_string(),
            rows: vec![
                RowData {
                    key: "msg-0".to_string(),
                    role: "user",
                    body: "can you use a music api or smth, makes green green real, playing now in your tab, something like that, and play that in current youtube".to_string(),
                    at: "2026-11-09T14:44:00Z".to_string(),
                    ..RowData::default()
                },
                RowData {
                    key: "msg-1".to_string(),
                    role: "agent",
                    body: "Playing now in your YouTube tab: **massive green day** — `Cinnamon Girl` (8yr-old).\n\n```text\ntrack is running (04:48)\n```".to_string(),
                    at: "2026-11-09T14:45:00Z".to_string(),
                    ..RowData::default()
                },
            ],
            edit: TextEdit::new(""),
            model: "Automatic Fallback".to_string(),
            live: true,
            api_host: api_host(),
            api_port: api_port(),
            chat_id: crate::notes::mint_id("rune"),
            workspace_id: "ws-harness".to_string(),
            chat_ready: false,
            run_started_ms: None,
            aborting: false,
            pending_saves: Vec::new(),
            refresh_chat: None,
            scroll_pill: rune::Live::new(0.0),
            hover: crate::motion::HoverSet::default(),
            notes: crate::notes::NotesState::default(),
            ask: crate::ask::AskState::default(),
            run_target: "local".to_string(),
            usage: UsageTotals::default(),
            rail_hover: None,
            usage_open: false,
            stats_open: false,
            agent_config: crate::agent_config::AgentConfigState::default(),
            provider_keys: crate::provider_keys::ProviderKeysState::default(),
            models: Vec::new(),
            models_loading: false,
            models_ok: false,
            models_last_try: f64::NEG_INFINITY,
            model_open: false,
            models_inbox: None,
            provider: ProviderState::default(),
            services_auto: false,
            settings: crate::settings::SettingsState::default(),
            audio: crate::audio::AudioEngine::new(),
            voice: crate::voice::VoiceBus::default(),
            inbox: None,
            copied_code: None,
            copied_at: None,
            expanded_diffs: std::collections::HashSet::new(),
            expanded_artifacts: std::collections::HashSet::new(),
            expanded_compactions: std::collections::HashSet::new(),
            artifact_review: None,
            artifact_undo: std::collections::HashMap::new(),
            artifact_undo_inbox: None,
            copied_messages: std::collections::HashMap::new(),
            rewind_armed: std::collections::HashMap::new(),
            rewind_inbox: None,
            fork_busy: None,
            fork_error: None,
            fork_open: None,
            fork_inbox: None,
            queue: crate::session_history::SessionQueue::default(),
            active_subagent: None,
            drill_inbox: None,
            drill_key: None,
            child_runs: std::collections::HashMap::new(),
            draft_attachments: Vec::new(),
            attachments_error: None,
            attachments_dragging: false,
            attachment_preview: None,
            document: crate::document_preview::AttachmentDocumentState::default(),
            refresh_list: false,
            pending_rekey: None,
            seen_rows: std::collections::HashSet::new(),
            scroll_place: ScrollPlace::default(),
            image_zoom: rune_kit::ImageZoom::new(),
            body_rev: 0,
            canonical_cache: std::cell::RefCell::new(None),
            canonical_knobs: rune_knobs::Knobs::default(),
            canonical_view: session_view::ViewState::default(),
            popup: Default::default(),
            shell_follow: std::collections::HashMap::new(),
            shell_fetched_at: 0.0,
            full_codemode: None,
            permission_pending: Vec::new(),
            permission_fetched_at: 0.0,
            permission_inbox: None,
            drill_canonical: std::cell::RefCell::new(None),
            drill_canonical_sig: std::cell::Cell::new(0),
            dock: session_view::dock::Dock::default(),
            canonical_find: opencode_feature_find::Find::default(),
            find_transcript: None,
            find_transcript_fp: 0,
            todo_open: false,
            todo_ticks: opencode_feature_timeline_extras::todos::Ticks::default(),
            canonical_inbox: None,
            inbox_sig: Vec::new(),
        }
    }

    /// Stress scene: 10k rows for the virtualization parity check.
    /// Snap/test fixture only.
    #[cfg(any(test, feature = "rune-snap"))]
    pub fn stress() -> Self {
        let mut rows = Vec::with_capacity(10_000);
        for i in 0..10_000 {
            let (role, body) = if i % 3 == 0 {
                (
                    "user",
                    format!("prompt {i}: please summarize the workspace state"),
                )
            } else {
                (
                    "agent",
                    format!("answer {i}: applied 3 edits across 2 files, tests passing"),
                )
            };
            rows.push(RowData {
                key: format!("msg-{i}"),
                role,
                body,
                at: String::new(),
                ..RowData::default()
            });
        }
        Self {
            title: "Stress — 10k rows".to_string(),
            rows,
            edit: TextEdit::new(""),
            model: "Automatic Fallback".to_string(),
            live: false,
            api_host: api_host(),
            api_port: api_port(),
            chat_id: crate::notes::mint_id("rune"),
            workspace_id: "ws-harness".to_string(),
            chat_ready: false,
            run_started_ms: None,
            aborting: false,
            pending_saves: Vec::new(),
            refresh_chat: None,
            scroll_pill: rune::Live::new(0.0),
            hover: crate::motion::HoverSet::default(),
            notes: crate::notes::NotesState::default(),
            ask: crate::ask::AskState::default(),
            run_target: "local".to_string(),
            usage: UsageTotals::default(),
            rail_hover: None,
            usage_open: false,
            stats_open: false,
            agent_config: crate::agent_config::AgentConfigState::default(),
            provider_keys: crate::provider_keys::ProviderKeysState::default(),
            models: Vec::new(),
            models_loading: false,
            models_ok: false,
            models_last_try: f64::NEG_INFINITY,
            model_open: false,
            models_inbox: None,
            provider: ProviderState::default(),
            services_auto: false,
            settings: crate::settings::SettingsState::default(),
            audio: crate::audio::AudioEngine::new(),
            voice: crate::voice::VoiceBus::default(),
            inbox: None,
            copied_code: None,
            copied_at: None,
            expanded_diffs: std::collections::HashSet::new(),
            expanded_artifacts: std::collections::HashSet::new(),
            expanded_compactions: std::collections::HashSet::new(),
            artifact_review: None,
            artifact_undo: std::collections::HashMap::new(),
            artifact_undo_inbox: None,
            copied_messages: std::collections::HashMap::new(),
            rewind_armed: std::collections::HashMap::new(),
            rewind_inbox: None,
            fork_busy: None,
            fork_error: None,
            fork_open: None,
            fork_inbox: None,
            queue: crate::session_history::SessionQueue::default(),
            active_subagent: None,
            drill_inbox: None,
            drill_key: None,
            child_runs: std::collections::HashMap::new(),
            draft_attachments: Vec::new(),
            attachments_error: None,
            attachments_dragging: false,
            attachment_preview: None,
            document: crate::document_preview::AttachmentDocumentState::default(),
            refresh_list: false,
            pending_rekey: None,
            seen_rows: std::collections::HashSet::new(),
            scroll_place: ScrollPlace::default(),
            image_zoom: rune_kit::ImageZoom::new(),
            body_rev: 0,
            canonical_cache: std::cell::RefCell::new(None),
            canonical_knobs: rune_knobs::Knobs::default(),
            canonical_view: session_view::ViewState::default(),
            popup: Default::default(),
            shell_follow: std::collections::HashMap::new(),
            shell_fetched_at: 0.0,
            full_codemode: None,
            permission_pending: Vec::new(),
            permission_fetched_at: 0.0,
            permission_inbox: None,
            drill_canonical: std::cell::RefCell::new(None),
            drill_canonical_sig: std::cell::Cell::new(0),
            dock: session_view::dock::Dock::default(),
            canonical_find: opencode_feature_find::Find::default(),
            find_transcript: None,
            find_transcript_fp: 0,
            todo_open: false,
            todo_ticks: opencode_feature_timeline_extras::todos::Ticks::default(),
            canonical_inbox: None,
            inbox_sig: Vec::new(),
        }
    }

    /// Parity scene: a live run mid-tool (reasoning + running/finished tool +
    /// answer-status note), so the activity timeline is screenshot-testable
    /// without a server.
    pub fn stream_demo() -> Self {
        let mut state = Self::new_empty();
        state.title = "Stream".to_string();
        state.live = true;
        state.chat_id = "stream-demo".to_string();
        state.chat_ready = true;
        let mut accum = StreamAccum {
            agent: "Orchestrator".to_string(),
            ..StreamAccum::default()
        };
        let mut rate = crate::stream_accum::RateAccum::default();
        accum.apply(
            &mut rate,
            &crate::stream_accum::Delta {
                kind: "reasoning".to_string(),
                text: "I should inspect the current player state first.".to_string(),
                agent: Some("Orchestrator".to_string()),
                ..crate::stream_accum::Delta::default()
            },
            1,
        );
        accum.apply(
            &mut rate,
            &crate::stream_accum::Delta {
                kind: "tool_started".to_string(),
                tool: Some("grep".to_string()),
                args: Some(r#"{"pattern":"Cinnamon Girl","path":"music/"}"#.to_string()),
                agent: Some("Orchestrator".to_string()),
                ..crate::stream_accum::Delta::default()
            },
            2,
        );
        accum.apply(
            &mut rate,
            &crate::stream_accum::Delta {
                kind: "tool_finished".to_string(),
                tool: Some("grep".to_string()),
                ok: Some(true),
                ms: Some(42),
                text: "music/player.rs:88: Cinnamon Girl".to_string(),
                agent: Some("Orchestrator".to_string()),
                ..crate::stream_accum::Delta::default()
            },
            3,
        );
        accum.apply(
            &mut rate,
            &crate::stream_accum::Delta {
                kind: "text".to_string(),
                text: "Playing **Cinnamon Girl** in your YouTube tab now — the track is at 04:48."
                    .to_string(),
                agent: Some("Orchestrator".to_string()),
                ..crate::stream_accum::Delta::default()
            },
            4,
        );
        state.rows = vec![
            RowData {
                key: "stream-user".to_string(),
                role: "user",
                body: "play that in the current youtube tab".to_string(),
                at: "2026-11-12T12:00:00Z".to_string(),
                ..RowData::default()
            },
            RowData {
                key: "stream-live".to_string(),
                role: "agent",
                at: "2026-11-12T12:00:04Z".to_string(),
                duration: "active".to_string(),
                agent_name: "Orchestrator".to_string(),
                is_streaming: true,
                accum: Some(accum),
                ..RowData::default()
            },
        ];
        state
    }

    /// Parity scene: a completed row with the trace accordion open.
    pub fn trace_demo() -> Self {
        let mut state = Self::new_empty();
        state.title = "Trace".to_string();
        state.live = false;
        let reasoning = StreamSegment::Reasoning {
            text: "I checked the player state before answering.".to_string(),
            agent: Some("Orchestrator".to_string()),
            ms: Some(3_000),
        };
        let tool = StreamSegment::Tool {
            ev: Box::new(crate::stream_accum::LiveToolEvent {
                id: "trace-tool".to_string(),
                name: "grep".to_string(),
                args: Some(r#"{"pattern":"Cinnamon Girl","path":"music/"}"#.to_string()),
                status: crate::stream_accum::ToolStatus::Completed,
                ok: Some(true),
                ms: Some(42),
                preview: Some("music/player.rs:88: Cinnamon Girl".to_string()),
                agent: Some("Orchestrator".to_string()),
                children: Vec::new(),
                child_session: None,
                background_status: None,
                metadata: None,
            }),
        };
        let answer = "Playing **Cinnamon Girl** in your YouTube tab now — the track is at 04:48.";
        state.rows = vec![
            RowData {
                key: "trace-user".to_string(),
                role: "user",
                body: "play that in the current youtube tab".to_string(),
                at: "2026-11-12T12:00:00Z".to_string(),
                ..RowData::default()
            },
            RowData {
                key: "trace-agent".to_string(),
                role: "agent",
                body: answer.to_string(),
                at: "2026-11-12T12:00:08Z".to_string(),
                duration: "8s".to_string(),
                agent_name: "Orchestrator".to_string(),
                show_trace: true,
                trace_open: true,
                timeline: vec![reasoning.clone(), tool.clone()],
                activity: vec![reasoning, tool],
                final_text: answer.to_string(),
                has_usage: true,
                tokens_in: 1240,
                tokens_out: 86,
                run_usage: Some(RunUsage {
                    input: 1240,
                    output: 86,
                    ..RunUsage::default()
                }),
                ..RowData::default()
            },
        ];
        state
    }

    /// Parity scene: one user turn whose parent ran twice after the child
    /// reported, expanded so the single `Worked for 10s` trace shows both
    /// runs' thoughts, the opencode subagent event row, the earlier answer as
    /// a text block, and no synthetic Update row.
    pub fn trace_multirun_demo() -> Self {
        let mut state = Self::new_empty();
        state.title = "Trace".to_string();
        state.live = false;
        let delegate = StreamSegment::Tool {
            ev: Box::new(crate::stream_accum::LiveToolEvent {
                id: "delegate-78".to_string(),
                name: "delegate".to_string(),
                args: Some(
                    r#"{"items":[{"agent":"Developer","title":"1+1 · Dev","task":"how much is 1+1?"}]}"#
                        .to_string(),
                ),
                status: crate::stream_accum::ToolStatus::Completed,
                ok: Some(true),
                ms: None,
                preview: None,
                agent: None,
                children: vec![crate::stream_accum::ChildRef {
                    chat_id: "del-78ce63e531".to_string(),
                    agent_name: Some("Developer".to_string()),
                    label: Some("1+1 · Dev".to_string()),
                    ..crate::stream_accum::ChildRef::default()
                }],
                child_session: None,
                background_status: None,
                metadata: None,
            }),
        };
        let first = "I've called Dev with the question — it's queued now (`del-78ce63e531`). I'll relay its answer as soon as it reports back.";
        let answer = "Dev came back: **1 + 1 = 2**. Anything else you want it to handle?";
        state.rows = vec![
            RowData {
                key: "trace-multirun-user".to_string(),
                role: "user",
                body: "hey, call dev and ask how much is 1+1".to_string(),
                ..RowData::default()
            },
            RowData {
                key: "trace-multirun-agent".to_string(),
                role: "agent",
                body: answer.to_string(),
                final_text: answer.to_string(),
                duration: "10s".to_string(),
                show_trace: true,
                trace_open: true,
                turn_runs: vec![
                    TurnRun {
                        activity: vec![
                            StreamSegment::Reasoning {
                                text: "The user wants me to call Developer and ask how much 1+1 is. Delegate to Developer."
                                    .to_string(),
                                agent: None,
                                ms: Some(6_065),
                            },
                            delegate,
                        ],
                        final_text: first.to_string(),
                        ..TurnRun::default()
                    },
                    TurnRun {
                        activity: vec![StreamSegment::Reasoning {
                            text: "Relay briefly.".to_string(),
                            agent: None,
                            ms: Some(1_500),
                        }],
                        final_text: answer.to_string(),
                        ..TurnRun::default()
                    },
                ],
                ..RowData::default()
            },
        ];
        state
    }

    #[cfg(any(test, feature = "rune-snap"))]
    pub fn transcript_rows(&self) -> Vec<TranscriptRow> {
        use stark_kit::Role;
        self.rows
            .iter()
            .map(|r| {
                let role = match r.role {
                    "user" => Role::User,
                    "error" => Role::Error,
                    "system" => Role::System,
                    _ => Role::Agent,
                };
                TranscriptRow::new(&r.key, role, r.body.len())
            })
            .collect()
    }
}

fn bg() -> rune::Color {
    rune::color::hex("#0a0a0a").unwrap_or(rune::Color::BLACK)
}

/// Rune Kit's neutral tokens, for the few Rune-Kit widgets that ask for a
/// `Kit` (radar spinner, odometer, image preview). Their colours are passed
/// explicitly, so only structural defaults come from here.
pub(crate) fn with_kit<R>(f: impl FnOnce(&rune_kit::Kit) -> R) -> R {
    thread_local! {
        static KIT: rune_kit::Kit = rune_kit::Kit::neutral(true);
    }
    KIT.with(f)
}

/// Standalone window size (the shell has its own static): keeps the
/// full-viewport lightbox at the reference UI's 92vw/86vh without threading dimensions
/// through every transcript builder.
static mut TRANSCRIPT_WINDOW: (f32, f32) = (468.0, 720.0);

pub(crate) fn transcript_window() -> (f32, f32) {
    // SAFETY: views run single-threaded on the UI thread.
    unsafe { TRANSCRIPT_WINDOW }
}

/// Markdown block rendering lives in `md_render` (a direct `Markdown.tsx` port).
fn render_body<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    key: &str,
    body: &str,
    body_ink: &'static str,
) -> El {
    md_render::render_body(s, which, key, body, body_ink)
}

/// Markdown at a caller-chosen type scale (home rows are 15.5pt, the sheet
/// keeps 12.5pt).
fn render_body_styled<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    key: &str,
    body: &str,
    body_ink: &'static str,
    body_style: rune::tok::TextStyle,
) -> El {
    md_render::render_body_styled(s, which, key, body, body_ink, body_style)
}

/// PromptDock's file limits (`MAX_FILES` / `MAX_FILE_SIZE`).
pub const MAX_ATTACHMENTS: usize = 8;
pub const MAX_ATTACHMENT_BYTES: u64 = 20 * 1024 * 1024;

/// Shared send path (button + Enter): stage the field as a user row, mark the
/// run live, and spawn the blocking chat-run thread into `inbox`.
/// Attachments count as content, so an attachment-only send is allowed; the
/// text is only cleared once staging succeeded (the reference UI's guard keeps a live
/// run's draft in place).
pub fn stage_send(s: &mut RuneTranscriptState) -> bool {
    stage_send_with_mode(s, crate::stream::SubmitMode::Default)
}

/// Mode-aware send. Follows `vendor/opencode/packages/desktop/.../session/inbox/send.rs:218-220`.
/// Stark-owned UI note: modifier wiring (Mod/Alt+Enter) is not yet exposed by
/// every composer surface, so callers pass `Default` unless they know the mode.
pub fn stage_send_with_mode(s: &mut RuneTranscriptState, mode: crate::stream::SubmitMode) -> bool {
    use crate::stream::SubmitMode;
    let prompt = s.edit.text.trim().to_string();
    if s.aborting || (prompt.is_empty() && s.draft_attachments.is_empty()) {
        return false;
    }
    if s.run_target == "cloud" {
        if stage_cloud_send(s, prompt) {
            s.edit.text.clear();
            s.edit.anchor = 0;
            s.edit.focus = 0;
            return true;
        }
        return false;
    }
    // A running turn takes a text prompt through its steering queue (the
    // reference queue pullout). Attachments need a fresh turn, so they wait.
    if s.live {
        if !s.draft_attachments.is_empty() {
            s.queue.error = Some("Wait for this run to finish before attaching files.".to_string());
            return false;
        }
        // Follows `send.rs:220`: `QueueFirst` always queues while busy;
        // otherwise the follow-up preference (Stark default `steer`) decides,
        // with `Alternate` flipping it.
        let delivery = match mode {
            SubmitMode::QueueFirst => "queue",
            SubmitMode::Alternate => "queue",
            SubmitMode::Default | SubmitMode::InPlace => "steer",
        };
        if prompt.is_empty()
            || !crate::session_history::start_queue_send_with_delivery(s, prompt, delivery)
        {
            return false;
        }
        s.edit.text.clear();
        s.edit.anchor = 0;
        s.edit.focus = 0;
        s.attachments_error = None;
        return true;
    }
    let attachments = s.draft_attachments.clone();
    if stage_send_prompt_with_attachments(s, prompt, attachments) {
        s.edit.text.clear();
        s.edit.anchor = 0;
        s.edit.focus = 0;
        // The reference UI's PromptDock clears both dock lists after `handleSend`.
        s.draft_attachments.clear();
        s.attachments_error = None;
        true
    } else {
        false
    }
}

/// One picked path becomes a local draft card (`id` empty until upload).
/// The reference UI's `addFiles`: drop >20 MB files, dedupe by name+size, cap at eight,
/// and report the matching amber line.
///
/// Shared by the transcript composer and canvas card docks so both surfaces
/// enforce the same limits.
pub fn add_attachment_paths_to(
    attachments: &mut Vec<ChatAttachment>,
    error: &mut Option<String>,
    paths: &[std::path::PathBuf],
) {
    if paths.is_empty() {
        return;
    }
    let mut valid = Vec::new();
    for path in paths {
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if size > MAX_ATTACHMENT_BYTES {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let mime = crate::chats::mime_for_path(path);
        valid.push(ChatAttachment {
            id: String::new(),
            name: name.to_string(),
            file_type: mime.to_string(),
            size,
            path: path.to_string_lossy().into_owned(),
            is_image: mime.starts_with("image/"),
            url: None,
        });
    }
    let size_rejected = valid.len() != paths.len();
    let mut dropped = false;
    for file in valid {
        if attachments
            .iter()
            .any(|item| item.id.is_empty() && item.name == file.name && item.size == file.size)
        {
            dropped = true;
            continue;
        }
        attachments.push(file);
    }
    if attachments.len() > MAX_ATTACHMENTS {
        let extra = attachments.len() - MAX_ATTACHMENTS;
        attachments.truncate(MAX_ATTACHMENTS);
        dropped |= extra > 0;
    }
    if size_rejected {
        *error = Some("Files must be 20 MB or smaller.".to_string());
    } else if dropped {
        *error = Some(format!(
            "You can attach up to {MAX_ATTACHMENTS} files at once."
        ));
    } else if !attachments.is_empty() {
        *error = None;
    }
}

pub fn add_attachment_paths(s: &mut RuneTranscriptState, paths: &[std::path::PathBuf]) {
    add_attachment_paths_to(&mut s.draft_attachments, &mut s.attachments_error, paths);
}

/// Remove one deck card. Local picks have no id yet (the composer passes
/// `local:<index>`); restored uploads pass their id. Clearing back under the
/// cap also drops the reference UI's "up to 8" line.
pub fn remove_attachment_from(
    attachments: &mut Vec<ChatAttachment>,
    error: &mut Option<String>,
    target: &str,
) {
    if let Some(index) = target
        .strip_prefix("local:")
        .and_then(|value| value.parse::<usize>().ok())
    {
        if index < attachments.len() {
            attachments.remove(index);
        }
    } else {
        attachments.retain(|file| file.id != target);
    }
    if attachments.len() < MAX_ATTACHMENTS
        && error
            .as_deref()
            .is_some_and(|message| message.contains("up to 8"))
    {
        *error = None;
    }
}

pub fn remove_draft_attachment(s: &mut RuneTranscriptState, target: &str) {
    remove_attachment_from(&mut s.draft_attachments, &mut s.attachments_error, target);
}

/// The dock's attach button / dashed tile: one native file dialog per pick
/// (Rune selects a single path; drag-and-drop is the multi-file path).
pub fn open_attachment_picker<S: TranscriptHost + 'static>(
    _s: &mut S,
    which: Thread,
    tx: &mut rune::Tx,
) {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = tx;
        let target = match which {
            Thread::Main => crate::transport::WebTarget::Main,
            Thread::Open => crate::transport::WebTarget::Open,
            Thread::Card(_) => return,
        };
        crate::transport::pick_files(target);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let options = rune::FileDialogOptions {
            title: "Attach files".to_string(),
            ..Default::default()
        };
        tx.open_file(options, move |s: &mut S, result, _tx| match result {
            Ok(Some(path)) => add_attachment_paths(s.thread_mut(which), &[path]),
            Ok(None) => {}
            Err(error) => {
                s.thread_mut(which).attachments_error = Some(error.to_string());
            }
        });
    }
}

/// Drop files anywhere on the composer card (multi-file, unlike the picker).
pub fn drop_attachment_files(s: &mut RuneTranscriptState, files: &[std::path::PathBuf]) {
    add_attachment_paths(s, files);
    s.attachments_dragging = false;
}

/// The reference UI `chat.title` for a fresh conversation: first 32 chars + ellipsis.
fn chat_title(prompt: &str) -> String {
    let trimmed = prompt.trim();
    let head: String = trimmed.chars().take(32).collect();
    let head = if head.is_empty() {
        "New Conversation".to_string()
    } else {
        head
    };
    if trimmed.chars().count() > 32 {
        format!("{head}...")
    } else {
        head
    }
}

impl RuneTranscriptState {
    /// Rebuild the thread's usage totals from the loaded rows.
    ///
    /// Live runs already accumulate from `delta kind:"usage"` frames; a chat
    /// restored from history has no frames to replay, so the orb/popover read
    /// zero until this runs. Each agent row carries its persisted
    /// `metadata.usage`, which is also where retries and restored runs live.
    pub fn sync_usage_from_rows(&mut self) {
        let mut totals = UsageTotals::default();
        for row in &self.rows {
            if !row.has_usage {
                continue;
            }
            let (input, output, hits, cost) = match &row.run_usage {
                Some(u) => (u.input, u.output, u.cache_hit, u.cost),
                None => (row.tokens_in, row.tokens_out, 0, 0.0),
            };
            totals.input = totals.input.saturating_add(input);
            totals.output = totals.output.saturating_add(output);
            totals.cache_hit = totals.cache_hit.saturating_add(hits);
            totals.cost += cost;
            // The last usage-bearing call is the current context size.
            totals.active = input;
            totals.calls.push(UsageCall {
                agent: "chat".to_string(),
                model: self.model.clone(),
                input,
                output,
                hits,
                misses: input.saturating_sub(hits),
                cost,
                at: row.at.clone(),
            });
        }
        self.usage = totals;
    }
}

const RUN_RECOVERY_ATTEMPTS: u32 = 8;
const RUN_RECOVERY_BASE_MS: u64 = 250;

fn run_error_frame(message: impl Into<String>) -> crate::stream::SseFrame {
    crate::stream::SseFrame::new("error", serde_json::json!({"message": message.into()}))
}

fn run_done_frame(status: &str) -> crate::stream::SseFrame {
    crate::stream::SseFrame::new("done", serde_json::json!({"status": status}))
}

fn command_error(body: &Value, status: u16) -> String {
    body.get("error")
        .or_else(|| body.get("message"))
        .and_then(Value::as_str)
        .or_else(|| body.as_str())
        .filter(|message| !message.trim().is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("HTTP {status}"))
}

fn state_error_message(state: &Value) -> Option<String> {
    state
        .get("error")
        .and_then(Value::as_str)
        .filter(|message| !message.trim().is_empty())
        .map(ToString::to_string)
}

fn state_was_aborted(state: &Value) -> bool {
    state.get("active_node").and_then(Value::as_str) == Some("aborted")
}

/// Send the run command, retrying the same `command_id`/`id` when the reply is
/// lost. Before a retry, check the server's inbox and the delivered message:
/// OpenCode's outbox checks the inbox first, then the message, so a prompt that
/// arrived is never sent again.
#[cfg(not(target_arch = "wasm32"))]
fn post_run_command(
    host: &str,
    port: u16,
    chat_id: &str,
    path: &str,
    req: &crate::stream::RunRequest,
) -> Result<crate::transport::JsonResponse, String> {
    let inbox_path = format!("/api/chats/{chat_id}/inbox");
    let message_path = format!("/api/chats/{chat_id}/messages/{}", req.id);
    let mut attempt = 0u32;
    loop {
        let outcome = crate::transport::post_json_status(host, port, path, &req.to_json());
        let retryable = match &outcome {
            Ok(response) => response.status >= 500 || matches!(response.status, 408 | 425 | 429),
            Err(message) => !message.contains("401"),
        };
        if !retryable || attempt >= 4 {
            return outcome;
        }
        let in_inbox = crate::transport::get_json(host, port, &inbox_path)
            .ok()
            .and_then(|value| {
                value
                    .get("items")
                    .and_then(|items| items.as_array())
                    .cloned()
            })
            .is_some_and(|items| {
                items
                    .iter()
                    .any(|item| item.get("id").and_then(|id| id.as_str()) == Some(req.id.as_str()))
            });
        let delivered = crate::transport::get_json(host, port, &message_path)
            .ok()
            .and_then(|value| {
                value
                    .get("id")
                    .and_then(|id| id.as_str())
                    .map(str::to_string)
            })
            == Some(req.id.clone());
        if in_inbox || delivered {
            // The command landed; the run id comes from the live feed.
            return Ok(crate::transport::JsonResponse {
                status: 202,
                body: serde_json::json!({"after_seq": 0}),
            });
        }
        attempt += 1;
        std::thread::sleep(std::time::Duration::from_millis(200 * u64::from(attempt)));
    }
}

/// Drive one run from a blocking thread: command, live feed, and durable
/// recovery. Every frame lands in the same `mpsc` channel the poll hook drains.
#[cfg(not(target_arch = "wasm32"))]
fn drive_chat_run_native(
    host: &str,
    port: u16,
    chat_id: &str,
    req: crate::stream::RunRequest,
    tx: std::sync::mpsc::Sender<crate::stream::SseFrame>,
) {
    use crate::run_driver::{RetryBudget, RunDriver};
    use crate::stream::SseFrame;
    use stark_protocol::RecoveryEffect;

    let command_path = format!("/api/chats/{chat_id}/run");
    let mut driver = RunDriver::new();
    let response = match post_run_command(host, port, chat_id, &command_path, &req) {
        Ok(response) => response,
        Err(message) => {
            let _ = driver.refused(message.clone());
            let _ = tx.send(run_error_frame(message));
            return;
        }
    };
    // Admission is `CommandAccepted`; the 409 path keeps the legacy steer
    // fallback for servers that predate `delivery`.
    let admitted = match response.status {
        202 => crate::run_driver::admission_parts(&response.body),
        409 => {
            if !crate::transport::post_steer(host, port, chat_id, &req.id, &req.prompt) {
                let message = command_error(&response.body, response.status);
                let _ = driver.refused(message.clone());
                let _ = tx.send(run_error_frame(message));
                return;
            }
            crate::run_driver::admission_parts(&response.body)
        }
        status => {
            let message = command_error(&response.body, status);
            let _ = driver.refused(message.clone());
            let _ = tx.send(run_error_frame(message));
            return;
        }
    };
    let Some((run_id, after_seq)) = admitted else {
        let _ = tx.send(run_error_frame(
            "The run command did not return a durable cursor.",
        ));
        return;
    };
    let _ = driver.accepted(&run_id, after_seq);

    let events_path = format!("/api/chats/{chat_id}/events");
    let state_path = format!("/api/state?chat_id={chat_id}");
    let active_path = format!("/api/runs/active?chat_id={chat_id}");
    let mut budget = RetryBudget::new(RUN_RECOVERY_ATTEMPTS);

    // The machine owns the ordering (floor -> watermark -> durable catch-up
    // -> deduped live handoff -> terminal reconciliation). This loop only
    // executes its effects against the transport: catch-up first whenever one
    // is outstanding, otherwise read live.
    loop {
        if driver.is_terminal() {
            return;
        }
        if driver.needs_catch_up()
            && !recover_native(
                host,
                port,
                chat_id,
                &active_path,
                &state_path,
                &mut driver,
                &tx,
                &mut budget,
            )
        {
            return;
        }
        if driver.is_terminal() {
            return;
        }
        // One `/events` connection, matching upstream `event-feed.ts`: the
        // `server.connected` frame first, then the same stream. Catch-up
        // only happens on EOF (`stream_closed`), never by closing early.
        let mut settled = false;
        let mut dead = false;
        let mut stream_error: Option<String> = None;
        {
            let mut on_event = |frame: SseFrame| -> bool {
                if frame.event == "server.connected" {
                    let _ = driver.connected(&frame);
                    // Auxiliary snapshot, as before: totals while running.
                    if frame
                        .data
                        .get("running")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        if let Ok(state) = crate::transport::get_json(host, port, &state_path) {
                            if tx.send(SseFrame::new("state", state)).is_err() {
                                dead = true;
                                return false;
                            }
                        }
                    }
                    return true;
                }
                let (effects, apply) = driver.live(&frame);
                if let Some(frame) = apply {
                    if tx.send(frame).is_err() {
                        dead = true;
                        return false;
                    }
                }
                if effects
                    .iter()
                    .any(|effect| matches!(effect, RecoveryEffect::Settle { .. }))
                {
                    settled = true;
                    return false;
                }
                true
            };
            match crate::transport::get_sse(host, port, &events_path, &mut on_event) {
                Ok(()) => {}
                Err(message) => stream_error = Some(message),
            }
        }
        if dead || settled || driver.is_terminal() {
            return;
        }
        if let Some(message) = stream_error {
            if crate::transport::is_locked_error(&message) {
                let _ = tx.send(run_error_frame(message));
                return;
            }
            // Any other EOF is not success: feed it to the machine and
            // recover through the durable log at the top of the loop.
        }
        let _ = driver.stream_closed();
    }
}

/// One recovery pass for an outstanding catch-up: fast-path reconcile, then
/// the durable fetch, then back to live. Returns false when the driver
/// settled or failed and the caller must stop.
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
fn recover_native(
    host: &str,
    port: u16,
    chat_id: &str,
    active_path: &str,
    state_path: &str,
    driver: &mut crate::run_driver::RunDriver,
    tx: &std::sync::mpsc::Sender<crate::stream::SseFrame>,
    budget: &mut crate::run_driver::RetryBudget,
) -> bool {
    use crate::stream::SseFrame;

    // Fast path, as before: a finished run settles without a replay.
    if probe_settled_native(host, port, active_path, state_path, driver, tx) {
        return false;
    }
    if !budget.take() {
        let _ = tx.send(run_error_frame(
            "Lost the run feed and could not confirm whether the run finished. Reopen the chat to refresh.",
        ));
        return false;
    }
    // Auxiliary snapshot before the replay, as before.
    if let Ok(state) = crate::transport::get_json(host, port, state_path) {
        if tx.send(SseFrame::new("state", state)).is_err() {
            return false;
        }
    }
    // Durable catch-up at the machine's cursor, then back to live.
    let log_base = format!("/api/chats/{chat_id}/log");
    if !catch_up_native(
        host,
        port,
        &log_base,
        state_path,
        active_path,
        driver,
        tx,
        budget,
    ) {
        return false;
    }
    std::thread::sleep(std::time::Duration::from_millis(RUN_RECOVERY_BASE_MS));
    true
}

/// Reconcile a possibly-finished run without a replay: when the active-run
/// probe says the chat is idle, settle from `/api/state`. Returns true when
/// the driver settled and the caller must stop.
#[cfg(not(target_arch = "wasm32"))]
fn probe_settled_native(
    host: &str,
    port: u16,
    active_path: &str,
    state_path: &str,
    driver: &mut crate::run_driver::RunDriver,
    tx: &std::sync::mpsc::Sender<crate::stream::SseFrame>,
) -> bool {
    use crate::stream::SseFrame;

    let active = match crate::transport::get_json(host, port, active_path) {
        Ok(value) => Some(value),
        Err(message) if crate::transport::is_locked_error(&message) => {
            let _ = tx.send(run_error_frame(message));
            return true;
        }
        Err(_) => None,
    };
    if active
        .as_ref()
        .and_then(|value| value.get("running").and_then(Value::as_bool))
        != Some(false)
    {
        return false;
    }
    let Ok(state) = crate::transport::get_json(host, port, state_path) else {
        let _ = tx.send(run_done_frame("complete"));
        return true;
    };
    let had_error = state_error_message(&state).is_some();
    let aborted = state_was_aborted(&state);
    if tx.send(SseFrame::new("state", state)).is_err() {
        return true;
    }
    if had_error {
        return true;
    }
    let status = if aborted {
        stark_protocol::RunStatus::Aborted
    } else {
        stark_protocol::RunStatus::Complete
    };
    let _ = driver.reconciled(status);
    let _ = tx.send(run_done_frame(if aborted { "aborted" } else { "complete" }));
    true
}

/// Durable catch-up: replay `/log` from the machine's cursor, apply the
/// durable frames the machine keeps, drain the buffered live handoff, and
/// reconcile when the machine asks for the final state. Returns false when
/// the driver settled (terminal reached) and the caller must stop.
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
fn catch_up_native(
    host: &str,
    port: u16,
    log_base: &str,
    state_path: &str,
    active_path: &str,
    driver: &mut crate::run_driver::RunDriver,
    tx: &std::sync::mpsc::Sender<crate::stream::SseFrame>,
    budget: &mut crate::run_driver::RetryBudget,
) -> bool {
    use crate::stream::SseFrame;
    use stark_protocol::RecoveryEffect;

    // The cursor the machine asked for. `stream_closed` is a no-op in
    // terminal states, in which case there is nothing to fetch.
    if driver.is_terminal() {
        return false;
    }
    // Drive strictly off the machine's effects: each step returns the next
    // `FetchDurable` (or a terminal/reconcile effect).
    let mut effects = driver.stream_closed();
    loop {
        if driver.is_terminal() {
            return false;
        }
        let mut fetch_after: Option<u64> = None;
        let mut need_reconcile = false;
        for effect in &effects {
            match effect {
                RecoveryEffect::FetchDurable { after_seq } => fetch_after = Some(*after_seq),
                RecoveryEffect::FetchState => need_reconcile = true,
                RecoveryEffect::Settle { .. } => return false,
                RecoveryEffect::Fail { message } => {
                    let _ = tx.send(run_error_frame(message.clone()));
                    return false;
                }
                _ => {}
            }
        }
        if need_reconcile {
            return !probe_settled_native(host, port, active_path, state_path, driver, tx);
        }
        let Some(after_seq) = fetch_after else {
            // No fetch requested (e.g. duplicate close): back to live.
            return true;
        };
        // One replay pass. Frames the machine drops (already applied) are
        // filtered by `durable_ui_frame` + `ApplyDurable`, so a reconnect
        // never duplicates or loses a row and needs no `reset`.
        let log_path = format!("{log_base}?after={after_seq}&follow=1");
        let mut synced = false;
        let mut stop = false;
        let mut resync: Option<u64> = None;
        {
            let mut on_log = |frame: SseFrame| -> bool {
                if frame.event == "log.synced" {
                    let (synced_effects, ready) = driver.log_synced();
                    for frame in ready {
                        if tx.send(frame).is_err() {
                            stop = true;
                            return false;
                        }
                    }
                    effects = synced_effects;
                    synced = true;
                    return false;
                }
                let step_effects = driver.durable(&frame);
                let mut apply = false;
                for effect in &step_effects {
                    match effect {
                        RecoveryEffect::ApplyDurable { .. } => apply = true,
                        RecoveryEffect::Settle { status } => {
                            // Terminal durable boundary: synthesise the done
                            // frame the live feed would have carried.
                            let done = match status {
                                stark_protocol::RunStatus::Aborted => "aborted",
                                stark_protocol::RunStatus::Error => "error",
                                stark_protocol::RunStatus::Complete => "complete",
                            };
                            let _ = tx.send(run_done_frame(done));
                            stop = true;
                        }
                        _ => {}
                    }
                }
                effects = step_effects;
                if stop {
                    return false;
                }
                if apply {
                    if let Some(frame) = crate::stream::durable_ui_frame(frame) {
                        if tx.send(frame).is_err() {
                            stop = true;
                            return false;
                        }
                    }
                }
                true
            };
            let _ = crate::transport::get_sse(host, port, &log_path, &mut on_log);
        }
        if stop || driver.is_terminal() {
            return false;
        }
        // Interpret the pass's terminal effects before looping.
        let mut saw_fetch_state = false;
        let mut saw_settle = false;
        for effect in &effects {
            match effect {
                RecoveryEffect::FetchState => saw_fetch_state = true,
                RecoveryEffect::Settle { .. } => saw_settle = true,
                RecoveryEffect::FetchDurable { after_seq } => resync = Some(*after_seq),
                RecoveryEffect::Fail { message } => {
                    let _ = tx.send(run_error_frame(message.clone()));
                    return false;
                }
                _ => {}
            }
        }
        if saw_settle {
            return false;
        }
        if saw_fetch_state {
            return !probe_settled_native(host, port, active_path, state_path, driver, tx);
        }
        if let Some(after_seq) = resync {
            if !budget.take() {
                let _ = tx.send(run_error_frame(
                    "Lost the run feed and could not confirm whether the run finished. Reopen the chat to refresh.",
                ));
                return false;
            }
            effects = vec![RecoveryEffect::FetchDurable { after_seq }];
            continue;
        }
        if !synced {
            if !budget.take() {
                let _ = tx.send(run_error_frame(
                    "Lost the run feed and could not confirm whether the run finished. Reopen the chat to refresh.",
                ));
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(RUN_RECOVERY_BASE_MS * 2));
            effects = driver.stream_closed();
            continue;
        }
        return true;
    }
}

/// Native follower for a chat whose run was started elsewhere (for example a
/// cloud handoff). It starts with the live feed, whose `server.connected`
/// event carries the durable watermark, and recovers through `/log` on EOF.
#[cfg(not(target_arch = "wasm32"))]
fn drive_attach_native(
    host: String,
    port: u16,
    chat_id: String,
    tx: std::sync::mpsc::Sender<crate::stream::SseFrame>,
) {
    use crate::run_driver::{RetryBudget, RunDriver};
    use crate::stream::SseFrame;
    use stark_protocol::RecoveryEffect;

    let events_path = format!("/api/chats/{chat_id}/events");
    let state_path = format!("/api/state?chat_id={chat_id}");
    let active_path = format!("/api/runs/active?chat_id={chat_id}");
    let mut driver = RunDriver::new();
    let mut budget = RetryBudget::new(RUN_RECOVERY_ATTEMPTS);

    // No admission: the run started elsewhere. The first `server.connected`
    // synthesises `CommandAccepted` (run id + watermark as floor), then the
    // loop is the same machine-driven pump as `drive_chat_run_native`.
    // History is already loaded, so the floor only bounds new frames.
    loop {
        if driver.is_terminal() {
            return;
        }
        if driver.needs_catch_up()
            && !recover_native(
                &host,
                port,
                &chat_id,
                &active_path,
                &state_path,
                &mut driver,
                &tx,
                &mut budget,
            )
        {
            return;
        }
        if driver.is_terminal() {
            return;
        }
        let mut settled = false;
        let mut dead = false;
        let mut stream_error: Option<String> = None;
        {
            let mut on_event = |frame: SseFrame| -> bool {
                if frame.event == "server.connected" {
                    if driver.is_connecting() {
                        // Synthesise admission from the watermark frame.
                        let (seq, _) = crate::run_driver::connected_parts(&frame);
                        let run_id = crate::run_driver::connected_run_id(&frame)
                            .unwrap_or_else(|| chat_id.clone());
                        let _ = driver.accepted(&run_id, seq);
                    }
                    let _ = driver.connected(&frame);
                    let running = frame
                        .data
                        .get("running")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if running {
                        if let Ok(state) = crate::transport::get_json(&host, port, &state_path) {
                            if tx.send(SseFrame::new("state", state)).is_err() {
                                dead = true;
                                return false;
                            }
                        }
                    }
                    return true;
                }
                // Frames before admission (history race) are ignored: the
                // REST history already covers them.
                if driver.is_connecting() {
                    return true;
                }
                let (effects, apply) = driver.live(&frame);
                if let Some(frame) = apply {
                    if tx.send(frame).is_err() {
                        dead = true;
                        return false;
                    }
                }
                if effects
                    .iter()
                    .any(|effect| matches!(effect, RecoveryEffect::Settle { .. }))
                {
                    settled = true;
                    return false;
                }
                true
            };
            match crate::transport::get_sse(&host, port, &events_path, &mut on_event) {
                Ok(()) => {}
                Err(message) => stream_error = Some(message),
            }
        }
        if dead || settled || driver.is_terminal() {
            return;
        }
        if let Some(message) = stream_error {
            if crate::transport::is_locked_error(&message) {
                let _ = tx.send(run_error_frame(message));
                return;
            }
        }
        // A follower with no admission yet has no cursor: reopen and wait
        // for the watermark instead of fetching from zero.
        if driver.is_connecting() {
            if !budget.take() {
                let _ = tx.send(run_error_frame(
                    "Lost the run feed and could not confirm whether the run finished. Reopen the chat to refresh.",
                ));
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(RUN_RECOVERY_BASE_MS));
            continue;
        }
        let _ = driver.stream_closed();
    }
}

#[cfg(target_arch = "wasm32")]
async fn sleep_ms(ms: i32) {
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        if let Some(window) = web_sys::window() {
            let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
        }
    });
    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
}

/// Browser twin of [`drive_chat_run_native`].
#[cfg(target_arch = "wasm32")]
async fn drive_chat_run_wasm(
    req: crate::stream::RunRequest,
    chat_id: String,
    tx: std::sync::mpsc::Sender<crate::stream::SseFrame>,
) {
    use crate::run_driver::{RetryBudget, RunDriver};
    use crate::stream::SseFrame;
    use stark_protocol::RecoveryEffect;

    let command_path = format!("/api/chats/{chat_id}/run");
    let mut driver = RunDriver::new();
    let response = match crate::transport::fetch_send_status(
        "POST",
        &command_path,
        Some(&req.to_json()),
    )
    .await
    {
        Ok(response) => response,
        Err(message) => {
            let _ = driver.refused(message.clone());
            let _ = tx.send(run_error_frame(message));
            return;
        }
    };
    let admitted = match response.status {
        202 => crate::run_driver::admission_parts(&response.body),
        409 => {
            if !crate::transport::fetch_steer(&chat_id, &req.id, &req.prompt).await {
                let message = command_error(&response.body, response.status);
                let _ = driver.refused(message.clone());
                let _ = tx.send(run_error_frame(message));
                return;
            }
            crate::run_driver::admission_parts(&response.body)
        }
        status => {
            let message = command_error(&response.body, status);
            let _ = driver.refused(message.clone());
            let _ = tx.send(run_error_frame(message));
            return;
        }
    };
    let Some((run_id, after_seq)) = admitted else {
        let _ = tx.send(run_error_frame(
            "The run command did not return a durable cursor.",
        ));
        return;
    };
    let _ = driver.accepted(&run_id, after_seq);

    let events_path = format!("/api/chats/{chat_id}/events");
    let state_path = format!("/api/state?chat_id={chat_id}");
    let active_path = format!("/api/runs/active?chat_id={chat_id}");
    let mut budget = RetryBudget::new(RUN_RECOVERY_ATTEMPTS);

    loop {
        if driver.is_terminal() {
            return;
        }
        if driver.needs_catch_up()
            && !recover_wasm(
                &chat_id,
                &active_path,
                &state_path,
                &mut driver,
                &tx,
                &mut budget,
            )
            .await
        {
            return;
        }
        if driver.is_terminal() {
            return;
        }
        let mut settled = false;
        let mut dead = false;
        let mut on_event = |frame: SseFrame| -> bool {
            if frame.event == "server.connected" {
                let _ = driver.connected(&frame);
                if frame
                    .data
                    .get("running")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    let tx = tx.clone();
                    let state_path = state_path.clone();
                    wasm_bindgen_futures::spawn_local(async move {
                        if let Ok(state) = crate::transport::fetch_json(&state_path).await {
                            let _ = tx.send(SseFrame::new("state", state));
                        }
                    });
                }
                return true;
            }
            let (effects, apply) = driver.live(&frame);
            if let Some(frame) = apply {
                if tx.send(frame).is_err() {
                    dead = true;
                    return false;
                }
            }
            if effects
                .iter()
                .any(|effect| matches!(effect, RecoveryEffect::Settle { .. }))
            {
                settled = true;
                return false;
            }
            true
        };
        let result = match crate::transport::open_sse(&events_path).await {
            Ok(response) => crate::transport::read_sse(response, &mut on_event).await,
            Err(message) => Err(message),
        };
        if dead || settled || driver.is_terminal() {
            return;
        }
        if let Err(message) = result {
            if crate::transport::is_locked_error(&message) {
                let _ = tx.send(run_error_frame(message));
                return;
            }
            // Any other EOF is not success: feed it to the machine and
            // recover through the durable log at the top of the loop.
        }
        let _ = driver.stream_closed();
    }
}

/// Wasm twin of [`recover_native`].
#[cfg(target_arch = "wasm32")]
async fn recover_wasm(
    chat_id: &str,
    active_path: &str,
    state_path: &str,
    driver: &mut crate::run_driver::RunDriver,
    tx: &std::sync::mpsc::Sender<crate::stream::SseFrame>,
    budget: &mut crate::run_driver::RetryBudget,
) -> bool {
    use crate::stream::SseFrame;

    if probe_settled_wasm(active_path, state_path, driver, tx).await {
        return false;
    }
    if !budget.take() {
        let _ = tx.send(run_error_frame(
            "Lost the run feed and could not confirm whether the run finished. Reopen the chat to refresh.",
        ));
        return false;
    }
    if let Ok(state) = crate::transport::fetch_json(state_path).await {
        if tx.send(SseFrame::new("state", state)).is_err() {
            return false;
        }
    }
    let log_base = format!("/api/chats/{chat_id}/log");
    if !catch_up_wasm(&log_base, state_path, active_path, driver, tx, budget).await {
        return false;
    }
    sleep_ms(RUN_RECOVERY_BASE_MS as i32).await;
    true
}

/// Wasm twin of [`probe_settled_native`].
#[cfg(target_arch = "wasm32")]
async fn probe_settled_wasm(
    active_path: &str,
    state_path: &str,
    driver: &mut crate::run_driver::RunDriver,
    tx: &std::sync::mpsc::Sender<crate::stream::SseFrame>,
) -> bool {
    use crate::stream::SseFrame;

    let active = match crate::transport::fetch_json(active_path).await {
        Ok(value) => Some(value),
        Err(message) if crate::transport::is_locked_error(&message) => {
            let _ = tx.send(run_error_frame(message));
            return true;
        }
        Err(_) => None,
    };
    if active
        .as_ref()
        .and_then(|value| value.get("running").and_then(Value::as_bool))
        != Some(false)
    {
        return false;
    }
    let Ok(state) = crate::transport::fetch_json(state_path).await else {
        let _ = tx.send(run_done_frame("complete"));
        return true;
    };
    let had_error = state_error_message(&state).is_some();
    let aborted = state_was_aborted(&state);
    if tx.send(SseFrame::new("state", state)).is_err() {
        return true;
    }
    if had_error {
        return true;
    }
    let status = if aborted {
        stark_protocol::RunStatus::Aborted
    } else {
        stark_protocol::RunStatus::Complete
    };
    let _ = driver.reconciled(status);
    let _ = tx.send(run_done_frame(if aborted { "aborted" } else { "complete" }));
    true
}

/// Wasm twin of [`catch_up_native`].
#[cfg(target_arch = "wasm32")]
async fn catch_up_wasm(
    log_base: &str,
    state_path: &str,
    active_path: &str,
    driver: &mut crate::run_driver::RunDriver,
    tx: &std::sync::mpsc::Sender<crate::stream::SseFrame>,
    budget: &mut crate::run_driver::RetryBudget,
) -> bool {
    use crate::stream::SseFrame;
    use stark_protocol::RecoveryEffect;

    if driver.is_terminal() {
        return false;
    }
    let mut effects = driver.stream_closed();
    loop {
        if driver.is_terminal() {
            return false;
        }
        let mut fetch_after: Option<u64> = None;
        let mut need_reconcile = false;
        for effect in &effects {
            match effect {
                RecoveryEffect::FetchDurable { after_seq } => fetch_after = Some(*after_seq),
                RecoveryEffect::FetchState => need_reconcile = true,
                RecoveryEffect::Settle { .. } => return false,
                RecoveryEffect::Fail { message } => {
                    let _ = tx.send(run_error_frame(message.clone()));
                    return false;
                }
                _ => {}
            }
        }
        if need_reconcile {
            return !probe_settled_wasm(active_path, state_path, driver, tx).await;
        }
        let Some(after_seq) = fetch_after else {
            return true;
        };
        let log_path = format!("{log_base}?after={after_seq}&follow=1");
        let mut synced = false;
        let mut stop = false;
        let mut resync: Option<u64> = None;
        {
            let mut on_log = |frame: SseFrame| -> bool {
                if frame.event == "log.synced" {
                    let (synced_effects, ready) = driver.log_synced();
                    for frame in ready {
                        if tx.send(frame).is_err() {
                            stop = true;
                            return false;
                        }
                    }
                    effects = synced_effects;
                    synced = true;
                    return false;
                }
                let step_effects = driver.durable(&frame);
                let mut apply = false;
                for effect in &step_effects {
                    match effect {
                        RecoveryEffect::ApplyDurable { .. } => apply = true,
                        RecoveryEffect::Settle { status } => {
                            let done = match status {
                                stark_protocol::RunStatus::Aborted => "aborted",
                                stark_protocol::RunStatus::Error => "error",
                                stark_protocol::RunStatus::Complete => "complete",
                            };
                            let _ = tx.send(run_done_frame(done));
                            stop = true;
                        }
                        _ => {}
                    }
                }
                effects = step_effects;
                if stop {
                    return false;
                }
                if apply {
                    if let Some(frame) = crate::stream::durable_ui_frame(frame) {
                        if tx.send(frame).is_err() {
                            stop = true;
                            return false;
                        }
                    }
                }
                true
            };
            match crate::transport::open_sse(&log_path).await {
                Ok(response) => {
                    let _ = crate::transport::read_sse(response, &mut on_log).await;
                }
                Err(_) => {}
            }
        }
        if stop || driver.is_terminal() {
            return false;
        }
        let mut saw_fetch_state = false;
        let mut saw_settle = false;
        for effect in &effects {
            match effect {
                RecoveryEffect::FetchState => saw_fetch_state = true,
                RecoveryEffect::Settle { .. } => saw_settle = true,
                RecoveryEffect::FetchDurable { after_seq } => resync = Some(*after_seq),
                RecoveryEffect::Fail { message } => {
                    let _ = tx.send(run_error_frame(message.clone()));
                    return false;
                }
                _ => {}
            }
        }
        if saw_settle {
            return false;
        }
        if saw_fetch_state {
            return !probe_settled_wasm(active_path, state_path, driver, tx).await;
        }
        if let Some(after_seq) = resync {
            if !budget.take() {
                let _ = tx.send(run_error_frame(
                    "Lost the run feed and could not confirm whether the run finished. Reopen the chat to refresh.",
                ));
                return false;
            }
            effects = vec![RecoveryEffect::FetchDurable { after_seq }];
            continue;
        }
        if !synced {
            if !budget.take() {
                let _ = tx.send(run_error_frame(
                    "Lost the run feed and could not confirm whether the run finished. Reopen the chat to refresh.",
                ));
                return false;
            }
            sleep_ms((RUN_RECOVERY_BASE_MS * 2) as i32).await;
            effects = driver.stream_closed();
            continue;
        }
        return true;
    }
}

/// Stage an explicit prompt (map dock sends land here with the dock's text).
pub fn stage_send_prompt(s: &mut RuneTranscriptState, prompt: String) {
    let _ = stage_send_prompt_with_attachments(s, prompt, Vec::new());
}

/// Attach to a run that is already in flight (for example a cloud handoff
/// started before this desktop opened the chat). History is already loaded;
/// this follows only new events and recovers through the durable log on EOF.
pub fn attach_live_run(s: &mut RuneTranscriptState) -> bool {
    if s.live || s.aborting || s.chat_id.trim().is_empty() {
        return false;
    }
    s.live = true;
    s.aborting = false;
    s.run_started_ms = Some(crate::clock::monotonic_millis());
    if !s
        .rows
        .iter()
        .any(|row| row.key == crate::stream::LIVE_ROW_KEY)
    {
        s.rows.push(RowData {
            key: crate::stream::LIVE_ROW_KEY.to_string(),
            role: "agent",
            at: now_iso(),
            duration: "active".to_string(),
            agent_name: "Stark".to_string(),
            is_streaming: true,
            accum: Some(StreamAccum::default()),
            ..RowData::default()
        });
    }
    let (tx, rx) = std::sync::mpsc::channel();
    s.inbox = Some(rx);
    #[cfg(not(target_arch = "wasm32"))]
    {
        let host = s.api_host.clone();
        let port = s.api_port;
        let chat_id = s.chat_id.clone();
        std::thread::spawn(move || drive_attach_native(host, port, chat_id, tx));
        true
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (tx,);
        s.inbox = None;
        s.live = false;
        false
    }
}

/// Cloud target: create the local conversation when needed, then hand it to
/// the cloud with this prompt as the task. The shell switches backends once the
/// package lands.
fn stage_cloud_send(s: &mut RuneTranscriptState, prompt: String) -> bool {
    if prompt.is_empty() {
        s.attachments_error = Some("Type a prompt before sending to the cloud.".to_string());
        return false;
    }
    if !s.draft_attachments.is_empty() {
        s.attachments_error = Some(
            "Send attachments in a local chat first, then move the chat to the cloud.".to_string(),
        );
        return false;
    }
    #[cfg(target_arch = "wasm32")]
    {
        s.attachments_error = Some("Switch to the cloud backend from the desktop app.".to_string());
        return false;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if !s.chat_ready || s.chat_id.trim().is_empty() {
            match crate::transport::create_chat(
                &s.api_host,
                s.api_port,
                &s.workspace_id,
                &chat_title(&prompt),
            ) {
                Ok(id) => {
                    s.chat_id = id.clone();
                    s.chat_ready = true;
                    s.pending_rekey = Some((s.workspace_id.clone(), id));
                    s.refresh_list = true;
                }
                Err(_) => {
                    s.attachments_error = Some("Could not create a conversation.".to_string());
                    return false;
                }
            }
        }
        s.attachments_error = None;
        crate::cloud::queue_composer_send(
            s.api_host.clone(),
            s.api_port,
            s.workspace_id.clone(),
            s.chat_id.clone(),
            prompt,
        )
    }
}

/// Stage a send with its dock attachments. Restored files already have ids;
/// local picks are uploaded synchronously first (after creating the chat, so
/// The upload has somewhere to land). A failure leaves the draft intact and
/// reports through the dock's amber line, exactly where the send came from.
pub fn stage_send_prompt_with_attachments(
    s: &mut RuneTranscriptState,
    prompt: String,
    attachments: Vec<ChatAttachment>,
) -> bool {
    stage_send_with_mode_and_attachments(s, prompt, attachments, crate::stream::SubmitMode::Default)
}

/// Busy-send admission for dock/card prompts (map, canvas, island surfaces).
/// Text goes through the reference queue pullout (`steer`/`queue`); local file
/// picks need a fresh turn so they wait, matching `stage_send`'s composer rule
/// and `send.rs:127-133` (uploads block the send).
fn admit_busy_prompt(
    s: &mut RuneTranscriptState,
    prompt: String,
    attachments: Vec<ChatAttachment>,
    delivery: &str,
) -> bool {
    let has_locals = attachments.iter().any(|file| file.id.is_empty());
    if has_locals {
        s.attachments_error =
            Some("Wait for this run to finish before attaching files.".to_string());
        return false;
    }
    if prompt.trim().is_empty() {
        return false;
    }
    crate::session_history::start_queue_send_with_delivery(s, prompt, delivery)
}

/// Byte-identical submit-mode entry point for dock sends.
/// Follows `vendor/opencode/packages/desktop/apps/desktop/src/session/inbox/send.rs:9-22,218-220`:
/// `Default` follows the follow-up preference (Stark default `steer`),
/// `Alternate` (Mod+Enter) flips it, `QueueFirst` (Alt+Enter) always queues
/// while busy, `InPlace` sends without scrolling (same delivery as `Default`).
/// Stark-owned concept preserved: multi-agent/island/cloud/group routing is
/// untouched; only the inbox `delivery` decision follows upstream.
pub fn stage_send_with_mode_and_attachments(
    s: &mut RuneTranscriptState,
    prompt: String,
    attachments: Vec<ChatAttachment>,
    mode: crate::stream::SubmitMode,
) -> bool {
    use crate::stream::SubmitMode;
    let prompt = prompt.trim().to_string();
    if (prompt.is_empty() && attachments.is_empty()) || s.aborting {
        return false;
    }
    // Busy: admit to the inbox with `steer`/`queue` instead of starting a
    // second run. Follows `admit_with(..., Delivery::Queue|Steer)` in
    // `send.rs:226`. No second live bubble, no second driver: the live run's
    // step loop picks the row up (`stark-core/src/lib.rs` steer intake top of
    // `turn_loop`, follow-up at turn end — mirrors `SessionInbox.plan`).
    // DIVERGES FROM vendor/opencode/packages/desktop (apps/desktop/src/session/inbox/send.rs):
    // Stark has no follow-up preference UI yet, so `Default` while busy is
    // always `steer`; `Alternate` flips to `queue`. The preference itself is
    // Stark-owned UI to be added later.
    if s.live {
        let delivery = match mode {
            SubmitMode::QueueFirst => "queue",
            SubmitMode::Alternate => "queue",
            SubmitMode::Default | SubmitMode::InPlace => "steer",
        };
        return admit_busy_prompt(s, prompt, attachments, delivery);
    }
    // Idle path below (unchanged): full driver with `steer` delivery.
    // The reference UI keeps the two dock lists separate: restored files are sent
    // as-is, picked files upload now, and the wire order is restored first.
    #[cfg_attr(target_arch = "wasm32", allow(unused_mut))]
    let mut send_attachments: Vec<ChatAttachment> = attachments
        .iter()
        .filter(|file| !file.id.is_empty())
        .cloned()
        .collect();
    let locals: Vec<std::path::PathBuf> = attachments
        .iter()
        .filter(|file| file.id.is_empty())
        .map(|file| std::path::PathBuf::from(&file.path))
        .collect();
    if !locals.is_empty() {
        #[cfg(not(target_arch = "wasm32"))]
        {
            // `handleSend` creates the conversation before uploading.
            if !s.chat_ready || s.chat_id.trim().is_empty() {
                match crate::transport::create_chat(
                    &s.api_host,
                    s.api_port,
                    &s.workspace_id,
                    &chat_title(&prompt),
                ) {
                    Ok(id) => {
                        s.chat_id = id.clone();
                        s.chat_ready = true;
                        s.pending_rekey = Some((s.workspace_id.clone(), id));
                        s.refresh_list = true;
                    }
                    Err(_) => {
                        s.attachments_error = Some("Could not create a conversation.".to_string());
                        return false;
                    }
                }
            }
            match crate::transport::upload_attachments(
                &s.api_host,
                s.api_port,
                &s.workspace_id,
                &s.chat_id,
                &locals,
            ) {
                Ok(value) => {
                    let uploaded: Vec<ChatAttachment> = value
                        .get("attachments")
                        .and_then(|v| v.as_array())
                        .map(|files| files.iter().map(ChatAttachment::from_json).collect())
                        .unwrap_or_default();
                    if uploaded.is_empty() {
                        s.attachments_error = Some("Your files could not be uploaded.".to_string());
                        return false;
                    }
                    send_attachments.extend(uploaded);
                }
                Err(_) => {
                    s.attachments_error = Some("Your files could not be uploaded.".to_string());
                    return false;
                }
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            s.attachments_error =
                Some("Use the browser picker to attach files in the web app.".to_string());
            return false;
        }
    }
    let file_count = send_attachments.len();
    let content = if prompt.is_empty() {
        format!(
            "Attached {file_count} file{}",
            if file_count > 1 { "s" } else { "" }
        )
    } else {
        prompt.clone()
    };
    let n = s.rows.len();
    s.rows.push(RowData {
        key: format!("user-{n}"),
        role: "user",
        body: content.clone(),
        raw_body: content,
        at: now_iso(),
        attachments: send_attachments.clone(),
        ..RowData::default()
    });
    // Show the live bubble immediately (the reference UI appends `house-live` on send,
    // before the first delta) with the same Thinking placeholder.
    s.rows.push(RowData {
        key: crate::stream::LIVE_ROW_KEY.to_string(),
        role: "agent",
        at: now_iso(),
        duration: "active".to_string(),
        agent_name: "Stark".to_string(),
        is_streaming: true,
        accum: Some(StreamAccum::default()),
        ..RowData::default()
    });
    s.live = true;
    s.aborting = false;
    s.run_started_ms = Some(crate::clock::monotonic_millis());
    // The abort path needs the same id the run started with.
    if s.chat_id.trim().is_empty() {
        s.chat_id = crate::notes::mint_id("rune");
        s.chat_ready = false;
    }
    let req = crate::stream::RunRequest {
        prompt,
        model: s.model.clone(),
        temperature: 0.7,
        workspace_path: String::new(),
        workspace_id: s.workspace_id.clone(),
        attachments: send_attachments,
        command_id: crate::stream::next_command_id(),
        id: crate::stream::next_message_id(),
        delivery: "steer".to_string(),
    };
    let workspace_id = s.workspace_id.clone();
    let title = chat_title(&req.prompt);
    let chat_id = s.chat_id.clone();
    let ready = s.chat_ready && !chat_id.trim().is_empty();
    let (tx, rx) = std::sync::mpsc::channel();
    s.inbox = Some(rx);
    let (host, port) = (s.api_host.clone(), s.api_port);
    // Browsers have no TCP sockets: drive the command, live feed, and durable
    // recovery over fetch into the same inbox the poll hook drains.
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let mut chat_id = chat_id;
        if !ready {
            match crate::transport::create_chat_wasm(&workspace_id, &title).await {
                Ok(id) => {
                    let _ = tx.send(crate::stream::SseFrame::new(
                        "chat",
                        serde_json::json!({"id": id, "workspace_id": workspace_id}),
                    ));
                    chat_id = id;
                }
                Err(message) => {
                    let _ = tx.send(crate::stream::SseFrame::new(
                        "error",
                        serde_json::json!({"message": message}),
                    ));
                    return;
                }
            }
        }
        drive_chat_run_wasm(req, chat_id, tx).await;
        let _ = (host, port);
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let mut chat_id = chat_id;
        if !ready {
            match crate::transport::create_chat(&host, port, &workspace_id, &title) {
                Ok(id) => {
                    let _ = tx.send(crate::stream::SseFrame::new(
                        "chat",
                        serde_json::json!({"id": id, "workspace_id": workspace_id}),
                    ));
                    chat_id = id;
                }
                Err(message) => {
                    let _ = tx.send(crate::stream::SseFrame::new(
                        "error",
                        serde_json::json!({"message": message}),
                    ));
                    return;
                }
            }
        }
        drive_chat_run_native(&host, port, &chat_id, req, tx);
    });
    true
}

fn push_error_row(s: &mut RuneTranscriptState, message: &str) -> String {
    let key = format!("error-{}-{}", crate::clock::now_millis(), s.rows.len());
    s.rows.push(RowData {
        key: key.clone(),
        role: "error",
        body: message.to_string(),
        at: now_iso(),
        ..RowData::default()
    });
    key
}

fn queue_save(
    s: &mut RuneTranscriptState,
    role: &str,
    content: String,
    metadata: serde_json::Value,
) {
    if s.workspace_id.trim().is_empty() || s.chat_id.trim().is_empty() {
        return;
    }
    s.pending_saves.push(crate::chats::ChatSave {
        workspace_id: s.workspace_id.clone(),
        chat_id: s.chat_id.clone(),
        role: role.to_string(),
        content,
        metadata,
    });
}

/// Freeze the live row into a normal agent row and queue its persistence.
///
/// - `error`: an inline error follows the partial response (the reference UI's `onError`
///   path persists the partial first, then the error).
/// - `stopped`: Stop button, `metadata.stopped = true`.
///
/// Returns true when an assistant save was queued.
pub fn finalize_run(s: &mut RuneTranscriptState, error: Option<String>, stopped: bool) -> bool {
    let Some(index) = s
        .rows
        .iter()
        .rposition(|row| row.accum.is_some() && row.is_streaming)
    else {
        if let Some(message) = error {
            push_error_row(s, &message);
            queue_save(s, "error", message, serde_json::Value::Null);
        }
        s.live = false;
        s.run_started_ms = None;
        return false;
    };
    if let Some(accum) = s.rows[index].accum.as_mut() {
        // Same clock domain as the delta stamps (`stream.rs` applies with
        // wall `now_millis`): mixing the monotonic domain here zeroed the
        // final thought's duration on every run.
        accum.close_reasoning(crate::clock::now_millis());
    }
    let Some(accum) = s.rows[index].accum.take() else {
        return false;
    };
    let has_partial = !accum.text.trim().is_empty()
        || !accum.reasoning.trim().is_empty()
        || !accum.segments.is_empty()
        || !accum.report.trim().is_empty();
    let is_error = error.is_some();
    let stopped = stopped || is_error;
    let content = if !accum.text.trim().is_empty() {
        accum.text.trim().to_string()
    } else {
        accum.report.trim().to_string()
    };
    let presentation =
        crate::stream_presentation::present_stream(&accum.segments, &content, false, &[]);
    let final_text = presentation.final_text;
    let activity = presentation.activity;
    let duration = s.run_started_ms.and_then(|start| {
        let secs = ((crate::clock::monotonic_millis() - start).max(0.0) / 1000.0).round() as u64;
        (secs > 0).then(|| format!("{secs}s"))
    });
    let run_usage = accum.usage.clone();
    let tokens_in = run_usage.input;
    let tokens_out = run_usage.output;
    let has_usage = accum.usage_json.is_some()
        || run_usage.input > 0
        || run_usage.output > 0
        || run_usage.cache_hit > 0
        || run_usage.cost > 0.0;

    // An error with no partial output removes the empty placeholder; the reference UI's
    // live bubble disappears and only the error row remains.
    if is_error && !has_partial {
        s.rows.remove(index);
    } else if stopped && !has_partial {
        // Stop before the first token: no partial message is persisted.
        s.rows.remove(index);
    } else {
        let row = &mut s.rows[index];
        row.body = final_text.clone();
        row.raw_body = content.clone();
        row.final_text = final_text.clone();
        row.timeline = accum.segments.clone();
        row.activity = activity.clone();
        // Every finished agent turn keeps its "Worked for …" summary. The
        // activity body may be empty (a text-only run, or an older row whose
        // timeline was not recorded); the header still tells the reader how
        // long it ran and opens whatever details we do have.
        row.show_trace = !activity.is_empty() || duration.is_some();
        row.hide_body = final_text.trim().is_empty();
        row.duration = duration.clone().unwrap_or_default();
        row.at = now_iso();
        row.agent_name = if accum.agent.is_empty() {
            row.agent_name.clone()
        } else {
            accum.agent.clone()
        };
        row.is_streaming = false;
        row.stopped = stopped;
        row.has_usage = has_usage;
        row.tokens_in = tokens_in;
        row.tokens_out = tokens_out;
        row.run_usage = Some(run_usage.clone());
        row.retry = None;
        row.live_status = None;
        row.accum = None;
    }

    let mut queued = false;
    if !is_error || has_partial {
        let mut metadata = serde_json::json!({
            "isTrace": true,
            "steps": [],
        });
        if has_usage {
            metadata["usage"] = accum
                .usage_json
                .clone()
                .unwrap_or_else(|| run_usage.to_json());
        }
        if let Some(duration) = &duration {
            metadata["duration"] = serde_json::json!(duration);
        }
        if !accum.reasoning.trim().is_empty() {
            metadata["thinking"] = serde_json::json!(accum.reasoning);
        }
        if !accum.segments.is_empty() {
            metadata["liveTimeline"] = serde_json::Value::Array(
                accum
                    .segments
                    .iter()
                    .map(crate::stream_accum::segment_to_json)
                    .collect(),
            );
        }
        if stopped {
            metadata["stopped"] = serde_json::json!(true);
        }
        if let Some(artifacts) = &accum.artifacts {
            metadata["artifacts"] = artifacts.clone();
        }
        queue_save(s, "agent", content, metadata);
        queued = true;
    }
    if let Some(message) = error {
        push_error_row(s, &message);
        queue_save(s, "error", message, serde_json::Value::Null);
    }
    coalesce_agent_turns(&mut s.rows);
    s.live = false;
    s.run_started_ms = None;
    queued
}

/// Shared stop path (composer Stop button): persist the partial immediately
/// (the reference UI's `handleCancel`), then fire-and-forget `POST /api/abort`.
pub fn stage_abort(s: &mut RuneTranscriptState) {
    if !s.live || s.aborting {
        return;
    }
    let _ = finalize_run(s, None, true);
    s.aborting = true;
    s.live = false;
    let (host, port, chat_id) = (s.api_host.clone(), s.api_port, s.chat_id.clone());
    // Browsers have no TCP sockets: abort over fetch, same as the run itself.
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let _ = crate::transport::fetch_abort(&chat_id).await;
        let _ = (host, port);
    });
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let _ = crate::transport::post_abort(&host, port, &chat_id);
    });
}

/// Host access for views composed into a larger shell: handlers stay typed to
/// The shell state while reading transcript data. The standalone transcript
/// view hosts itself. `Main` is the fallback thread; `Open` is the transcript
/// sheet's card thread (resolved through the sessions map — one page, chat
/// types only, no workspace routes). `Card` targets one canvas card by its
/// position in `Sessions::order` so its compact dock can host the same Ask
/// panel; the view is rebuilt with the current index every frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Thread {
    Main,
    Open,
    Card(usize),
}

pub trait TranscriptHost {
    fn thread(&self, which: Thread) -> &RuneTranscriptState;
    fn thread_mut(&mut self, which: Thread) -> &mut RuneTranscriptState;
}

impl TranscriptHost for RuneTranscriptState {
    fn thread(&self, _which: Thread) -> &RuneTranscriptState {
        self
    }
    fn thread_mut(&mut self, _which: Thread) -> &mut RuneTranscriptState {
        self
    }
}
impl crate::settings::SettingsHost for RuneTranscriptState {
    fn settings(&self) -> &crate::settings::SettingsState {
        &self.settings
    }
    fn settings_mut(&mut self) -> &mut crate::settings::SettingsState {
        &mut self.settings
    }
}

pub fn transcript_view(s: &RuneTranscriptState, cx: &mut Cx<RuneTranscriptState>) -> El {
    cx.press_on_return();
    let (w, h) = cx
        .window_layout("stark-transcript")
        .map(|r| (r[2], r[3]))
        .filter(|(w, h)| *w > 1.0 && *h > 1.0)
        .unwrap_or((468.0, 720.0));
    // SAFETY: views run single-threaded on the UI thread.
    unsafe {
        TRANSCRIPT_WINDOW = (w, h);
    }
    let mut root = transcript_body::<RuneTranscriptState>(s, Thread::Main);
    let pal = session_view::palette::pal(true);
    root = root.children(session_view::overlays(s, &pal, cx));
    root = root.children(opencode_ui::popup::view(s, &pal));
    // Canonical Find shortcuts + question keys (arrows/Enter/digits)
    // while a question shows.
    root.on_key(
        |s: &mut RuneTranscriptState, key: &rune::KeyEvent, tx: &mut rune::Tx| {
            opencode_feature_find::shortcut(s, key, tx)
                || opencode_feature_find::dismiss_key(s, key, tx)
                || session_view::dock::question::key(s, key, tx)
        },
    )
}

/// Transcript body shared by the standalone view and the shell: rows read
/// `s`, handlers resolve through `S: TranscriptHost` for `which` thread.
pub fn transcript_body<
    S: TranscriptHost
        + crate::settings::SettingsHost
        + session_view::TimelineHost
        + session_view::dock::DockHost
        + opencode_feature_timeline_extras::TodosHost
        + 'static,
>(
    host: &S,
    which: Thread,
) -> El {
    let s = host.thread(which);
    // Thread-local running banner lives in `transcript_body` (the shell's
    // sheet drops its own when the thread is live — see `sheet_running`).
    if s.live {
        return col()
            .key(format!("transcript-body-live-{}", s.chat_id))
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .fill(bg())
            .child(transcript_view_body::<S>(host, which));
    }
    transcript_view_body::<S>(host, which)
}

/// The body without the live banner (sheet uses this + its own banner).
pub fn transcript_view_body<
    S: TranscriptHost
        + crate::settings::SettingsHost
        + session_view::TimelineHost
        + session_view::dock::DockHost
        + opencode_feature_timeline_extras::TodosHost
        + 'static,
>(
    host: &S,
    which: Thread,
) -> El {
    let s = host.thread(which);
    let mut root = transcript_body_with::<S>(host, which, true, false, true, 0.0, 0.0, false);
    // The drill replaces the standalone view while open: composing the
    // canonical virtual scroll beside/over the legacy drill scroll trips
    // a Rune layout store bug (taffy index panic in growth computation).
    // The shell docks the same panel beside its sheet without the panic
    // (different composition); the standalone window is a dev surface.
    if let Some(panel) = subagent_panel::<S>(host, s, which, None, 420.0) {
        root = panel;
    }
    root
}

/// Deduped home transcript state (`MessageStream`): agent rows that merely
/// repeat an error row disappear, and rows group under local-day dividers.
struct HomeRows {
    visible: Vec<bool>,
    dividers: Vec<Option<String>>,
    /// `retryMap`: the last user prompt at or before each row. The reference UI builds it
    /// over the deduped list, so hidden internal/duplicate rows never leak a
    /// prompt. Empty prompt is a valid value (the retry button is still shown).
    retry_prompts: Vec<String>,
}

#[cfg(test)]
thread_local! {
    /// Transcript view builds on this thread.
    /// `scrolling_a_settled_home_transcript_does_not_rebuild_the_view` resets
    /// it before a scroll and expects Rune to reuse every mounted row.
    static TRANSCRIPT_VIEW_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn raw_of(row: &RowData) -> &str {
    if row.raw_body.is_empty() {
        &row.body
    } else {
        &row.raw_body
    }
}

/// FNV-1a over the row keys, with a separator between keys. A cheap version
/// for `virtual_rows_version`: any append, replace or reorder changes it, so
/// Rune may skip calling `key` for every row without risking stale keys.
fn row_keys_fingerprint(rows: &[RowData]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for row in rows {
        for &b in row.key.as_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// `MessageBubble`'s `src`: the persisted URL or the chat attachment endpoint.
/// The native image cache can also decode the upload's local path.
fn attachment_has_src(s: &RuneTranscriptState, file: &ChatAttachment) -> bool {
    file.url.as_deref().is_some_and(|url| !url.is_empty())
        || (!s.workspace_id.is_empty() && !s.chat_id.is_empty() && !file.id.is_empty())
        || (!file.path.is_empty() && std::path::Path::new(&file.path).exists())
}

/// Open a message attachment the way the reference UI's anchor does: the explicit URL,
/// or the local upload path as a `file:` URL. Server-only attachments have
/// no native download endpoint, so they keep the anchor's visual but no press.
fn attachment_open_url(s: &RuneTranscriptState, file: &ChatAttachment) -> Option<String> {
    let _ = s;
    #[cfg(target_arch = "wasm32")]
    let absolute = |url: &str| {
        if url.starts_with('/') {
            crate::transport::api_url(url)
        } else {
            url.to_string()
        }
    };
    #[cfg(not(target_arch = "wasm32"))]
    let absolute = |url: &str| url.to_string();
    if let Some(url) = file.url.as_deref().filter(|url| !url.is_empty()) {
        return Some(absolute(url));
    }
    if !file.path.is_empty() && std::path::Path::new(&file.path).exists() {
        let path = file.path.replace('\\', "/");
        return Some(format!("file:///{}", path.trim_start_matches('/')));
    }
    #[cfg(target_arch = "wasm32")]
    if !s.workspace_id.is_empty() && !s.chat_id.is_empty() && !file.id.is_empty() {
        return Some(absolute(&format!(
            "/api/workspaces/{}/chats/{}/attachments/{}",
            s.workspace_id, s.chat_id, file.id
        )));
    }
    None
}

fn attachment_image(
    s: &RuneTranscriptState,
    file: &ChatAttachment,
    size: f32,
) -> Option<rune::Image> {
    crate::image_cache::attachment(file, size, &s.workspace_id, &s.chat_id)
}

/// Where an audio row can play from. Local files stay local; API/remote
/// sources are resolved by the engine (native cache or web Blob URL).
fn audio_source(
    t: &RuneTranscriptState,
    file: &ChatAttachment,
) -> Option<crate::audio::AudioSource> {
    if !file.path.is_empty() && std::path::Path::new(&file.path).is_file() {
        return Some(crate::audio::AudioSource::File(std::path::PathBuf::from(
            &file.path,
        )));
    }
    if let Some(url) = attachment_open_url(t, file) {
        if let Some(path) = url.strip_prefix("file://") {
            let path = path.trim_start_matches('/');
            return Some(crate::audio::AudioSource::File(std::path::PathBuf::from(
                path,
            )));
        }
        if url.starts_with("http://") || url.starts_with("https://") || url.starts_with("blob:") {
            return Some(crate::audio::AudioSource::Url(url));
        }
        #[cfg(target_arch = "wasm32")]
        return Some(crate::audio::AudioSource::Url(crate::transport::api_url(
            &url,
        )));
        #[cfg(not(target_arch = "wasm32"))]
        if !t.workspace_id.is_empty() && !t.chat_id.is_empty() && !file.id.is_empty() {
            return Some(crate::audio::AudioSource::Url(format!(
                "http://{}:{}/api/workspaces/{}/chats/{}/attachments/{}",
                t.api_host, t.api_port, t.workspace_id, t.chat_id, file.id
            )));
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    if !t.workspace_id.is_empty() && !t.chat_id.is_empty() && !file.id.is_empty() {
        return Some(crate::audio::AudioSource::Url(format!(
            "http://{}:{}/api/workspaces/{}/chats/{}/attachments/{}",
            t.api_host, t.api_port, t.workspace_id, t.chat_id, file.id
        )));
    }
    None
}

fn audio_clock(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "--:--".to_string();
    }
    let total = seconds.floor() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

/// Inline player for one attachment. The row keeps the reference UI's `.message-audio`
/// container; the controls are Stark-native, so play/pause, seek, time and
/// mute read the same on every desktop.
fn home_audio_row<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    file: &ChatAttachment,
    id: &str,
    key: String,
) -> El {
    use crate::audio::AudioStatus;

    let t = s.thread(which);
    let snapshot = t.audio.snapshot(id).unwrap_or_default();
    let status = snapshot.status;
    let playing = status == AudioStatus::Playing;
    let loading = status == AudioStatus::Loading;
    let failed = status == AudioStatus::Failed;
    let duration = snapshot.duration;
    let progress = snapshot.progress();
    let muted = snapshot.muted;
    let source = audio_source(t, file);
    let open_url = attachment_open_url(t, file);
    let border = t.hover.border(
        format!("{key}-hover-border"),
        home_rgba(255.0, 255.0, 255.0, 0.1),
    );
    let set_border = border.clone();
    let play_id = id.to_string();
    let play_source = source.clone();
    let seek_id = id.to_string();
    let mute_id = id.to_string();
    let mut player = row()
        .key(key.clone())
        .role("group")
        .label(format!("Audio: {}", file.name))
        .help(file.name.clone())
        .items_center()
        .gap(6.0)
        .w(280.0)
        .max_w(280.0)
        .px(7.0)
        .py(5.0)
        .radius(9.0)
        .border(1.0, home_rgba(255.0, 255.0, 255.0, 0.1))
        .border_layout()
        .fill(home_rgba(0.0, 0.0, 0.0, 0.18))
        .hover(home_rgba(255.0, 255.0, 255.0, 0.045))
        .live_border(border.smooth(crate::motion::HOVER_SPRING))
        .hover_group()
        .on_hover_change(move |_s: &mut S, inside, tx| {
            set_border.set(if inside {
                home_rgba(255.0, 255.0, 255.0, 0.22)
            } else {
                home_rgba(255.0, 255.0, 255.0, 0.1)
            });
            tx.live_only();
        })
        .child(
            rune::el()
                .size(14.0, 14.0)
                .inert()
                .shape(crate::lucide_audio_lines(14.0, home_ink("#cfcfd6"))),
        )
        .child(
            rune::el()
                .key(format!("{key}-play"))
                .role("button")
                .focusable(true)
                .label(if playing { "Pause audio" } else { "Play audio" })
                .help(if playing { "Pause" } else { "Play" })
                .size(22.0, 22.0)
                .radius(6.0)
                .center()
                .hover(home_rgba(255.0, 255.0, 255.0, 0.075))
                .hover_group()
                .disabled(loading)
                .opacity(if loading { 0.45 } else { 1.0 })
                .on_press(move |s: &mut S| {
                    if loading {
                        return;
                    }
                    let thread = s.thread_mut(which);
                    match thread.audio.snapshot(&play_id).map(|snap| snap.status) {
                        Some(AudioStatus::Playing) => thread.audio.pause(&play_id),
                        Some(AudioStatus::Paused | AudioStatus::Ready | AudioStatus::Ended) => {
                            thread.audio.resume(&play_id)
                        }
                        _ => {
                            if let Some(source) = play_source.clone() {
                                thread.audio.play(&play_id, source);
                            }
                        }
                    }
                })
                .child(if playing {
                    rune::el()
                        .size(12.0, 12.0)
                        .inert()
                        .shape(crate::icons::pause(12.0, home_ink("#e4e4e7")))
                } else {
                    rune::el()
                        .size(12.0, 12.0)
                        .inert()
                        .shape(crate::icons::play(12.0, home_ink("#e4e4e7")))
                }),
        );
    if failed {
        player = player.child(
            text(
                snapshot
                    .error
                    .clone()
                    .unwrap_or_else(|| "Can't play this audio.".to_string()),
            )
            .grow(1.0)
            .min_w(0.0)
            .font(rune::tok::TextStyle::new(10.0, 400.0))
            .wrap()
            .color(home_ink("#fda4af")),
        );
        if let Some(url) = open_url {
            player = player.child(
                rune::el()
                    .key(format!("{key}-open"))
                    .role("button")
                    .focusable(true)
                    .label("Open audio")
                    .help("Open externally")
                    .h(20.0)
                    .px(6.0)
                    .radius(5.0)
                    .center()
                    .hover(home_rgba(255.0, 255.0, 255.0, 0.08))
                    .hover_group()
                    .on_press(move |_s: &mut S, tx: &mut rune::Tx| {
                        let _ = tx.open_url(&url);
                    })
                    .child(
                        text("Open")
                            .font(rune::tok::TextStyle::new(10.0, 600.0))
                            .color(home_ink("#e4e4e7")),
                    ),
            );
        }
    } else {
        let seek_duration = duration;
        let track = row()
            .key(format!("{key}-seek"))
            .role("slider")
            .label("Audio position")
            .grow(1.0)
            .min_w(56.0)
            .h(18.0)
            .items_center()
            .on_drag(
                move |s: &mut S, drag: &mut rune::Drag, _tx: &mut rune::Tx| {
                    let Some(duration) = seek_duration else {
                        return;
                    };
                    if !matches!(drag.phase, rune::Phase::Down | rune::Phase::Move) {
                        return;
                    }
                    let fraction = if drag.w > 0.0 {
                        (drag.x / drag.w).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    s.thread_mut(which)
                        .audio
                        .seek(&seek_id, duration * fraction as f64);
                },
            )
            .child(
                rune::el()
                    .w_full()
                    .h(4.0)
                    .radius(2.0)
                    .fill(home_rgba(255.0, 255.0, 255.0, 0.12))
                    .child(
                        rune::el()
                            .w_frac(progress)
                            .h(4.0)
                            .radius(2.0)
                            .fill(home_rgba(255.0, 255.0, 255.0, 0.58)),
                    ),
            );
        player = player.child(track).child(
            text(format!(
                "{} / {}",
                audio_clock(snapshot.position),
                duration.map_or("--:--".to_string(), audio_clock)
            ))
            .key(format!("{key}-time"))
            .w(58.0)
            .font(crate::motion::tabular(rune::tok::TextStyle::new(
                9.5, 400.0,
            )))
            .color(home_ink("#8d8d96")),
        );
    }
    player = player.child(
        rune::el()
            .key(format!("{key}-mute"))
            .role("button")
            .focusable(true)
            .label(if muted { "Unmute audio" } else { "Mute audio" })
            .help(if muted { "Unmute" } else { "Mute" })
            .size(18.0, 18.0)
            .radius(4.0)
            .center()
            .hover(home_rgba(255.0, 255.0, 255.0, 0.075))
            .hover_group()
            .on_press(move |s: &mut S| {
                let thread = s.thread_mut(which);
                let muted = thread
                    .audio
                    .snapshot(&mute_id)
                    .is_some_and(|snapshot| snapshot.muted);
                thread.audio.set_muted(&mute_id, !muted);
            })
            .child(rune::el().size(12.0, 12.0).inert().shape(if muted {
                crate::icons::volume_x(12.0, home_ink("#8d8d96"))
            } else {
                crate::icons::volume(12.0, home_ink("#8d8d96"))
            })),
    );
    player
}

/// `MessageBubble`’s `.message-attachments`: 86×66 image buttons, inline
/// audio players and file chips.
fn home_message_attachments<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    r: &RowData,
) -> Option<El> {
    if r.attachments.is_empty() {
        return None;
    }
    let t = s.thread(which);
    let mut deck = row()
        .key(format!("{}-attachments", r.key))
        .flex_wrap()
        .items_center()
        .gap(6.0)
        .mt(9.0);
    for (index, file) in r.attachments.iter().enumerate() {
        let id = if file.id.is_empty() {
            index.to_string()
        } else {
            file.id.clone()
        };
        let key = format!("{}-file-{}", r.key, id);
        let has_src = attachment_has_src(t, file);
        if file.is_image && has_src {
            let image = attachment_image(t, file, 86.0);
            let mut button = rune::el()
                .key(key.clone())
                .role("button")
                .focusable(true)
                .label(format!("Open {}", file.name))
                .size(86.0, 66.0)
                .radius(9.0)
                .border(1.0, home_rgba(255.0, 255.0, 255.0, 0.11))
                .border_layout()
                .fill(home_rgba(0.0, 0.0, 0.0, 0.2))
                .clip_rounded(9.0);
            if let Some(image) = image {
                // `.message-image:hover img { transform: scale(1.04) }`.
                // The button clips; only the image scales, so the 1 px frame
                // and the deck geometry stay put.
                let scale = t.hover.scale(format!("{key}-zoom"), 1.0);
                let on_hover = scale.clone();
                button = button
                    .on_hover_change(move |_s: &mut S, inside, tx| {
                        on_hover.set(if inside { 1.04 } else { 1.0 });
                        tx.live_only();
                    })
                    .child(
                        rune::el()
                            .size(84.0, 64.0)
                            .radius(8.0)
                            .live_scale(scale.smooth(crate::motion::HOVER_SPRING))
                            .pixels_fit(image.pixels(), rune::SurfaceFit::Fill)
                            .inert(),
                    );
            } else {
                button = button.center().child(
                    rune::el()
                        .size(16.0, 16.0)
                        .inert()
                        .shape(crate::lucide_image(16.0, home_ink("#c9c9d1"))),
                );
            }
            let file = file.clone();
            deck = deck.child(button.on_press(move |s: &mut S| {
                s.thread_mut(which).attachment_preview = Some(file.clone());
            }));
            continue;
        }
        if file.is_audio() && has_src {
            deck = deck.child(home_audio_row::<S>(s, which, file, &id, key));
            continue;
        }
        let src = has_src;
        let previewable = crate::document_preview::is_previewable(file);
        let open = attachment_open_url(t, file);
        let border = t.hover.border(
            format!("{key}-hover-border"),
            home_rgba(255.0, 255.0, 255.0, 0.1),
        );
        let set_border = border.clone();
        let mut chip = row()
            .key(key)
            .role(if previewable { "button" } else { "link" })
            .label(if previewable {
                format!("Preview {}", file.name)
            } else {
                format!("Download {}", file.name)
            })
            .items_center()
            .gap(5.0)
            .max_w(220.0)
            .px(7.0)
            .py(5.0)
            .radius(8.0)
            .border(1.0, home_rgba(255.0, 255.0, 255.0, 0.1))
            .border_layout()
            .fill(home_rgba(0.0, 0.0, 0.0, 0.16))
            .hover(home_rgba(255.0, 255.0, 255.0, 0.055))
            .live_border(border.smooth(crate::motion::HOVER_SPRING))
            .hover_group()
            .on_hover_change(move |_s: &mut S, inside, tx| {
                set_border.set(if inside {
                    home_rgba(255.0, 255.0, 255.0, 0.22)
                } else {
                    home_rgba(255.0, 255.0, 255.0, 0.1)
                });
                tx.live_only();
            })
            .child(rune::el().size(14.0, 14.0).inert().shape(if file.is_image {
                crate::lucide_image(14.0, home_ink("#cdcdd4"))
            } else {
                crate::lucide_file_text(14.0, home_ink("#cdcdd4"))
            }))
            .child(
                text(file.name.clone())
                    .min_w(0.0)
                    .grow(1.0)
                    .truncate()
                    .font(rune::tok::TextStyle::new(11.0, 400.0))
                    .color(home_ink("#cdcdd4"))
                    .group_color(home_ink("#ffffff")),
            );
        if src && !previewable {
            chip = chip.child(
                rune::el()
                    .size(12.0, 12.0)
                    .opacity(0.6)
                    .inert()
                    .shape(crate::lucide_download(12.0, home_ink("#cdcdd4"))),
            );
        }
        if previewable {
            let file = file.clone();
            chip = chip
                .help(format!("Preview {}", file.name))
                .on_press(move |s: &mut S| {
                    crate::document_preview::start(s.thread_mut(which), file.clone());
                });
        } else if let Some(url) = open {
            chip = chip.on_press(move |_: &mut S, tx: &mut rune::Tx| {
                let _ = tx.open_url(&url);
            });
        }
        deck = deck.child(chip);
    }
    Some(deck)
}

/// `message-lightbox`: fixed full-viewport preview with Rune-Kit's zoom/pan
/// stage (pinch, Ctrl-wheel, wheel-pan, double-click, Escape, close). The
/// image grows out of the thumbnail through the shared `message-lightbox-image`
/// key, as upstream's `image-preview` does.
#[allow(clippy::too_many_arguments)]
pub fn attachment_lightbox<S: TranscriptHost + 'static>(
    file: &ChatAttachment,
    window_w: f32,
    window_h: f32,
    workspace_id: &str,
    chat_id: &str,
    which: Thread,
    zoom: &rune_kit::ImageZoom,
    close: impl Fn(&mut S) + 'static,
) -> El {
    let close = std::rc::Rc::new(close);
    let max_w = (window_w * 0.92).clamp(280.0, 1200.0);
    let max_h = (window_h * 0.86).clamp(220.0, 2400.0);
    let image = crate::image_cache::attachment(file, max_w, workspace_id, chat_id);
    let Some(image) = image else {
        // No decodable pixels: keep a small named card so the attachment is
        // still identifiable, with the same backdrop and close affordance.
        return rune::el()
            .key("message-lightbox")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .fill(home_rgba(0.0, 0.0, 0.0, 0.82))
            .backdrop_blur(10.0)
            .center()
            .transition(crate::motion::fade_in(rune::Spring::smooth(0.16, 0.0)))
            .modal(true, {
                let close = close.clone();
                move |s: &mut S| close(s)
            })
            .child(
                col()
                    .key("message-lightbox-missing")
                    .w((max_w * 0.5).min(520.0))
                    .px(24.0)
                    .py(22.0)
                    .radius(14.0)
                    .border(1.0, home_rgba(255.0, 255.0, 255.0, 0.12))
                    .border_layout()
                    .fill(home_rgba(20.0, 20.0, 24.0, 0.96))
                    .child(
                        text(file.name.clone())
                            .font(rune::tok::TextStyle::new(13.5, 500.0))
                            .color(home_ink("#f0f0f2")),
                    )
                    .child(
                        text("Preview unavailable".to_string())
                            .font(rune::tok::TextStyle::new(11.5, 400.0))
                            .color(home_ink("#8d8d96")),
                    ),
            )
            .child(
                rune::el()
                    .key(rune_kit::image_zoom::CLOSE_KEY)
                    .pin(None, Some(18.0), Some(18.0), None)
                    .role("button")
                    .focusable(true)
                    .label("Close image preview")
                    .size(34.0, 34.0)
                    .radius(10.0)
                    .border(1.0, home_rgba(255.0, 255.0, 255.0, 0.14))
                    .border_layout()
                    .fill(home_rgba(20.0, 20.0, 24.0, 0.8))
                    .center()
                    .hover(home_rgba(255.0, 255.0, 255.0, 0.12))
                    .on_press({
                        let close = close.clone();
                        move |s: &mut S| close(s)
                    })
                    .child(rune::el().size(16.0, 16.0).inert().shape(crate::lucide_x(
                        16.0,
                        2.0,
                        home_ink("#dddddd"),
                    ))),
            );
    };
    let natural = image
        .size()
        .map(|[w, h]| [w as f32, h.max(1) as f32])
        .unwrap_or([max_w, (max_h * 0.62).min(520.0)]);
    let picture = rune::el()
        .key("message-lightbox-image")
        .pixels_fit(image.pixels(), rune::SurfaceFit::Fit);
    let preview = rune_kit::Preview::new(
        move |s: &mut S| &mut s.thread_mut(which).image_zoom,
        natural,
        picture,
    )
    .on_close({
        let close = close.clone();
        move |s: &mut S, _tx: &mut rune::Tx| close(s)
    })
    .labels("Zoom out", "Fit image", "Zoom in", "Close image preview");
    with_kit(|kit| {
        rune::el()
            .key("message-lightbox")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .child(
                rune::el()
                    .key("message-lightbox-scrim")
                    .absolute(0.0, 0.0)
                    .w_full()
                    .h_full()
                    .fill(home_rgba(0.0, 0.0, 0.0, 0.82))
                    .backdrop_blur(10.0),
            )
            .child(preview.build(zoom, kit, [window_w, window_h], false))
    })
}

/// `MessageBubble.copyMessage`: write the row's raw text and hold the
/// reference UI's 1.5s Check state. Every role gets the same confirmation —
/// user, error and agent copy feel identical.
fn copy_message<S: TranscriptHost + 'static>(
    s: &mut S,
    which: Thread,
    key: &str,
    text: String,
    tx: &mut rune::Tx,
) {
    tx.copy(text);
    s.thread_mut(which)
        .copied_messages
        .insert(key.to_string(), crate::clock::now_millis());
    // Poll again when the 1.5s window ends even if nothing else moves.
    tx.wake_after(std::time::Duration::from_millis(50));
}

/// First press arms the row; the 3.2s poll timeout disarms it. The reference UI keeps
/// this state local to each `MessageBubble`.
fn arm_rewind<S: TranscriptHost + 'static>(s: &mut S, which: Thread, key: &str, tx: &mut rune::Tx) {
    s.thread_mut(which)
        .rewind_armed
        .insert(key.to_string(), crate::clock::now_millis());
    tx.wake_after(std::time::Duration::from_millis(50));
}

/// Detach the active stream before `/rewind`: like `abortRef.current.abort()`
/// followed by `resetStream()`, no partial is finalized or persisted. The
/// server truncates and the fetched history replaces these rows.
fn detach_live_run(s: &mut RuneTranscriptState) {
    s.inbox = None;
    s.live = false;
    s.aborting = false;
    s.run_started_ms = None;
    s.pending_saves.clear();
    s.refresh_chat = None;
    s.rows
        .retain(|row| !(row.is_streaming || row.accum.is_some()));
}

/// Second press: POST `/rewind` and refetch the chat. Results land in
/// `rewind_inbox` for the poll hook, exactly like a run.
/// Canvas mini-bubble rewind entry: the same two-step rule as the full
/// transcript, targeting one message row in a card thread.
pub fn rewind_row(s: &mut RuneTranscriptState, row_id: &str, attachments: Vec<ChatAttachment>) {
    start_rewind(s, row_id.to_string(), attachments);
}

fn start_rewind(s: &mut RuneTranscriptState, row_id: String, attachments: Vec<ChatAttachment>) {
    if s.rewind_inbox.is_some() {
        return;
    }
    s.rewind_armed.remove(&row_id);
    detach_live_run(s);
    if s.chat_id.trim().is_empty() || s.workspace_id.trim().is_empty() {
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    let (host, port) = (s.api_host.clone(), s.api_port);
    let (workspace, chat) = (s.workspace_id.clone(), s.chat_id.clone());
    let (tx, rx) = std::sync::mpsc::channel();
    s.rewind_inbox = Some(rx);
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let result = (|| -> Result<RewindOk, String> {
            let body = serde_json::json!({
                "message_id": row_id,
                "restore_files": true,
                "force": false,
            });
            let value = crate::transport::send_json(
                &host,
                port,
                "POST",
                &format!("/api/workspaces/{workspace}/chats/{chat}/rewind"),
                &body,
            )?;
            let prompt = value
                .get("prompt")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let page = crate::transport::get_json(
                &host,
                port,
                &format!("/api/workspaces/{workspace}/chats/{chat}"),
            )?;
            Ok(RewindOk {
                row_id: row_id.clone(),
                prompt,
                attachments,
                rows: crate::chats::parse_messages(&page),
            })
        })();
        let _ = tx.send(result);
    });
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let result = async {
            let body = serde_json::json!({
                "message_id": row_id,
                "restore_files": true,
                "force": false,
            });
            let value = crate::transport::fetch_send(
                "POST",
                &format!("/api/workspaces/{workspace}/chats/{chat}/rewind"),
                Some(&body),
            )
            .await?;
            let prompt = value
                .get("prompt")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let page =
                crate::transport::fetch_json(&format!("/api/workspaces/{workspace}/chats/{chat}"))
                    .await?;
            Ok(RewindOk {
                row_id: row_id.clone(),
                prompt,
                attachments,
                rows: crate::chats::parse_messages(&page),
            })
        }
        .await;
        let _ = tx.send(result);
    });
}

/// Apply the reference UI's `handleRewind` result: defensive slice before the clicked
/// id, restore the prompt and the clicked message's attachments, then refresh
/// The sidebar. Failures stay silent: `HouseChat` declares `notification` but
/// never renders it, so the reference UI shows nothing either.
fn apply_rewind(s: &mut RuneTranscriptState, result: RewindOk) {
    let cut = result
        .rows
        .iter()
        .position(|row| row.key == result.row_id)
        .unwrap_or(result.rows.len());
    s.rows = result.rows[..cut]
        .iter()
        .map(crate::rune_canvas::row_from_chat)
        .collect();
    coalesce_agent_turns(&mut s.rows);
    s.sync_usage_from_rows();
    // The rows kept by the rewind are history again: no entrance replay when
    // they are scrolled back into view. The cut row is gone from the set, so
    // it starts fresh if it ever returns through a live append.
    s.mark_history_seen();
    s.edit.replace_text(result.prompt);
    s.draft_attachments = result.attachments;
    s.attachments_error = None;
    s.attachment_preview = None;
    s.rewind_armed.clear();
    s.live = false;
    s.aborting = false;
    s.run_started_ms = None;
    s.refresh_list = true;
}

/// Open the session-keyed drill (`SubagentSessionView`): replace the body
/// with the child chat. The workspace hint resolves like the reference UI's
/// `workspaceMatches` fallback — an explicit hint wins, else the parent
/// thread's workspace.
pub fn open_subagent(
    s: &mut RuneTranscriptState,
    child_id: &str,
    label: &str,
    child_workspace: Option<&str>,
) {
    let child_id = child_id.trim().to_string();
    if child_id.is_empty() {
        return;
    }
    let hint = child_workspace.unwrap_or("").trim();
    let workspace_id = if hint.is_empty() {
        s.workspace_id.clone()
    } else {
        hint.to_string()
    };
    let key = format!("{workspace_id}:{child_id}");
    // Same child: just ensure it is open, don't restart the fetch.
    if s.active_subagent.as_ref().is_some_and(|d| d.key() == key) {
        return;
    }
    let parent_title = if s.title.trim().is_empty() {
        "Subagent".to_string()
    } else {
        s.title.clone()
    };
    let label = if label.trim().is_empty() {
        "Subagent".to_string()
    } else {
        label.to_string()
    };
    let (tx, rx) = std::sync::mpsc::channel();
    s.drill_inbox = Some(rx);
    s.drill_key = Some(key.clone());
    s.active_subagent = Some(SubagentDrill {
        child_id: child_id.clone(),
        label,
        workspace_id: workspace_id.clone(),
        parent_title,
        rows: Vec::new(),
        loading: true,
        error: None,
        started_ms: crate::clock::now_millis(),
        child_running: true,
        child_status: "running".to_string(),
        last_status_poll_ms: 0,
        last_rows_poll_ms: 0,
    });
    #[cfg(target_arch = "wasm32")]
    {
        let path = format!("/api/workspaces/{workspace_id}/chats/{child_id}");
        wasm_bindgen_futures::spawn_local(async move {
            let result = crate::transport::fetch_json(&path)
                .await
                .map(|v| crate::chats::parse_messages(&v))
                .map_err(|e| e.to_string());
            let _ = tx.send(result);
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let host = s.api_host.clone();
        let port = s.api_port;
        std::thread::spawn(move || {
            let result = crate::transport::get_json(
                &host,
                port,
                &format!("/api/workspaces/{workspace_id}/chats/{child_id}"),
            )
            .map(|v| crate::chats::parse_messages(&v))
            .map_err(|e| e.to_string());
            let _ = tx.send(result);
        });
    }
}

/// Close the drill and drop any in-flight child fetch.
pub fn close_subagent(s: &mut RuneTranscriptState) {
    s.active_subagent = None;
    s.drill_inbox = None;
    s.drill_key = None;
}

/// Convert a fetched child message into a transcript row. Mirrors
/// `rune_canvas::row_from_chat` without the canvas dependency (transcript
/// cannot depend on the canvas; the canvas depends on the transcript).
fn drill_row_from_msg(r: &ChatMsgRow) -> RowData {
    RowData {
        key: r.key.clone(),
        role: match r.role.as_str() {
            "user" => "user",
            "error" => "error",
            _ => "agent",
        },
        body: r.body.clone(),
        raw_body: r.raw_body.clone(),
        at: r.at.clone(),
        duration: r.duration.clone(),
        show_trace: r.show_trace,
        hide_body: r.hide_body,
        event: r.event.clone(),
        event_tokens_before: r.event_tokens_before,
        event_input: r.event_input,
        event_output: r.event_output,
        event_status: r.event_status.clone(),
        event_summary: r.event_summary.clone(),
        event_error_type: r.event_error_type.clone(),
        event_error_message: r.event_error_message.clone(),
        has_usage: r.has_usage,
        tokens_in: r.tokens_in,
        tokens_out: r.tokens_out,
        agent_name: r.agent_name.clone(),
        timeline: r.timeline.clone(),
        activity: r.activity.clone(),
        final_text: r.final_text.clone(),
        thinking: r.thinking.clone(),
        steps: r.steps.clone(),
        stopped: r.stopped,
        retry: r.retry.clone(),
        live_status: r.live_status.clone(),
        run_usage: r.run_usage.clone(),
        artifacts: r.artifacts.clone(),
        attachments: r.attachments.clone(),
        metadata: r.metadata.clone(),
        ..RowData::default()
    }
}

/// Cheap signature over drill rows + identity (sync guard for the
/// synthetic canonical drill thread).
fn drill_rows_sig(rows: &[RowData], child_id: &str, live: bool) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut mix = |v: u64| {
        h ^= v.wrapping_add(0x9e37_79b9_7f4a_7c15);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    for b in child_id.bytes() {
        mix(u64::from(b));
    }
    mix(rows.len() as u64);
    mix(live as u64);
    let mut total = 0u64;
    for row in rows {
        total = total.wrapping_add(row.body.len() as u64);
        total = total.wrapping_add(row.timeline.len() as u64);
    }
    mix(total);
    if let Some(last) = rows.last() {
        for b in last.key.bytes() {
            mix(u64::from(b));
        }
        mix(last.body.len() as u64);
    }
    h
}

impl RuneTranscriptState {
    /// Sync the synthetic drill thread from `rows` (child history) and
    /// return its bridged canonical transcript. Interior-mutable so the
    /// drill view (which only has `&self`) can maintain it per frame.
    pub fn sync_drill_canonical(
        &self,
        rows: &[RowData],
        child_id: &str,
        workspace_id: &str,
        model: &str,
        live: bool,
    ) -> std::rc::Rc<opencode_kit::model::Transcript> {
        let sig = drill_rows_sig(rows, child_id, live);
        let mut slot = self.drill_canonical.borrow_mut();
        let thread = slot.get_or_insert_with(|| Box::new(RuneTranscriptState::new_empty()));
        if self.drill_canonical_sig.get() != sig {
            thread.rows = rows.to_vec();
            thread.chat_id = child_id.to_string();
            thread.workspace_id = workspace_id.to_string();
            thread.model = model.to_string();
            thread.live = live;
            // The synthetic thread's own caches start clean per sync.
            *thread.canonical_cache.borrow_mut() = None;
            self.drill_canonical_sig.set(sig);
        }
        crate::transcript_bridge::canonical_transcript(thread)
    }

    /// The open drill's canonical transcript + fingerprint, when `session`
    /// is the drill's child (host `with_transcript` fallback).
    pub fn drill_canonical(
        &self,
        session: &str,
    ) -> Option<(std::rc::Rc<opencode_kit::model::Transcript>, u64)> {
        let drill = self.active_subagent.as_ref()?;
        if drill.child_id != session {
            return None;
        }
        let rows = drill.rows.clone();
        let transcript = self.sync_drill_canonical(
            &rows,
            &drill.child_id,
            &drill.workspace_id,
            &self.model.clone(),
            drill.child_running,
        );
        let fingerprint = self
            .drill_canonical
            .borrow()
            .as_ref()
            .map(|thread| crate::transcript_bridge::fingerprint(thread))
            .unwrap_or(0);
        Some((transcript, fingerprint))
    }
}

/// Drain the drill inbox (called from the shell poll, like rewind).
/// Stale arrivals (key mismatch) are dropped.
pub fn poll_subagent(s: &mut RuneTranscriptState) -> bool {
    let Some(rx) = s.drill_inbox.as_ref() else {
        return false;
    };
    let mut changed = false;
    while let Ok(result) = rx.try_recv() {
        let key = s.drill_key.clone().unwrap_or_default();
        let Some(drill) = s.active_subagent.as_mut() else {
            continue;
        };
        if drill.key() != key {
            continue;
        }
        match result {
            Ok(msgs) => {
                drill.rows = msgs.iter().map(drill_row_from_msg).collect();
                coalesce_agent_turns(&mut drill.rows);
                drill.loading = false;
                drill.error = None;
            }
            Err(e) => {
                drill.loading = false;
                drill.error = Some(e);
            }
        }
        changed = true;
    }
    // Fetch settled: drop the channel but keep the key for staleness checks
    // until the next open.
    if changed {
        s.drill_inbox = None;
    }
    changed
}

/// Live drill polling, ported from opencode-rune `running_subagents` concept:
/// while a drill is open, refresh child run state (~2.5s) and re-fetch child
/// messages so activity streams instead of freezing on the first fetch.
/// Stark keeps its own durable-agents backend; only the polling semantics are
/// byte-identical to the reference.
pub fn poll_drill_live(s: &mut RuneTranscriptState) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = s;
        return false;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let Some(drill) = s.active_subagent.as_ref() else {
            return false;
        };
        let now = crate::clock::now_millis();
        // Throttle status to RUN_POLL_MS; rows slightly slower to avoid fetch storms.
        if now.saturating_sub(drill.last_status_poll_ms) < 2500
            && now.saturating_sub(drill.last_rows_poll_ms) < 4000
        {
            return false;
        }
        let child_id = drill.child_id.clone();
        let workspace_id = drill.workspace_id.clone();
        let api_host = s.api_host.clone();
        let api_port = s.api_port;
        let mut changed = false;

        // 1. Child run state via `/api/runs/active?chat_id=child`.
        if now.saturating_sub(drill.last_status_poll_ms) >= 2500 {
            if let Some(drill_mut) = s.active_subagent.as_mut() {
                drill_mut.last_status_poll_ms = now;
            }
            let running = crate::transport::get_json(
                &api_host,
                api_port,
                &format!("/api/runs/active?chat_id={child_id}"),
            )
            .ok()
            .and_then(|v| v.get("running").and_then(|r| r.as_bool()))
            .unwrap_or(false);
            // Fall back to agent store via subagents list when active endpoint is silent.
            let (running, status) = if running {
                (true, "running".to_string())
            } else {
                // `GET /api/workspaces/{ws}/chats/{parent}/subagents` carries the
                // durable agent status for this child.
                let parent_chat = s.chat_id.clone();
                let status = crate::transport::get_json(
                    &api_host,
                    api_port,
                    &format!("/api/workspaces/{workspace_id}/chats/{parent_chat}/subagents"),
                )
                .ok()
                .and_then(|v| v.get("subagents").cloned())
                .and_then(|arr| arr.as_array().cloned())
                .and_then(|list| {
                    list.into_iter().find_map(|item| {
                        let cid = item.get("child_id").and_then(|c| c.as_str())?;
                        if cid == child_id {
                            item.get("status")
                                .and_then(|st| st.as_str())
                                .map(|st| st.to_string())
                        } else {
                            None
                        }
                    })
                })
                .unwrap_or_else(|| "unknown".to_string());
                // `running` true while agent store says running/queued, or while the
                // drill still loads with no terminal rows.
                let running = matches!(status.as_str(), "running" | "queued" | "starting")
                    || (status == "unknown"
                        && s.active_subagent.as_ref().is_some_and(|d| d.loading));
                (running, status)
            };
            if let Some(drill_mut) = s.active_subagent.as_mut() {
                if drill_mut.child_running != running || drill_mut.child_status != status {
                    drill_mut.child_running = running;
                    drill_mut.child_status = status.clone();
                    changed = true;
                }
                // Keep the parent's delegation map in sync for the trace card.
                s.child_runs.insert(child_id.clone(), (running, status));
            }
        }

        // 2. Re-fetch child messages while running so the drill streams.
        let should_refetch = s.active_subagent.as_ref().is_some_and(|d| {
            d.child_running
                && now.saturating_sub(d.last_rows_poll_ms) >= 4000
                && s.drill_inbox.is_none()
        });
        if should_refetch {
            if let Some(drill_mut) = s.active_subagent.as_mut() {
                drill_mut.last_rows_poll_ms = now;
            }
            let (tx, rx) = std::sync::mpsc::channel();
            s.drill_inbox = Some(rx);
            {
                let host = api_host.clone();
                std::thread::spawn(move || {
                    let result = crate::transport::get_json(
                        &host,
                        api_port,
                        &format!("/api/workspaces/{workspace_id}/chats/{child_id}"),
                    )
                    .map(|v| crate::chats::parse_messages(&v))
                    .map_err(|e| e.to_string());
                    let _ = tx.send(result);
                });
            }
            changed = true;
        }
        changed
    } // cfg(not wasm)
}

/// Page background-shell output into the thread's follow cache (canonical
/// `TimelineHost::shell_output`/`shell_running` read it), throttled like the
/// other thread polls. Native only, mirroring `poll_child_runs`: known
/// shell ids come from tool metadata on this thread's rows.
pub fn poll_shell_follow(s: &mut RuneTranscriptState) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = s;
        return false;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let now = crate::clock::now_millis() as f64 / 1000.0;
        if now - s.shell_fetched_at < 0.25 {
            return false;
        }
        s.shell_fetched_at = now;
        let mut ids: Vec<String> = Vec::new();
        let mut collect = |ev: &crate::stream_accum::LiveToolEvent| {
            if let Some(id) = ev
                .metadata
                .as_ref()
                .and_then(|m| m.get("shellID"))
                .and_then(serde_json::Value::as_str)
            {
                if !id.is_empty() && !ids.iter().any(|known| known == id) {
                    ids.push(id.to_string());
                }
            }
        };
        for row in &s.rows {
            if let Some(accum) = &row.accum {
                for ev in &accum.tool_events {
                    collect(ev);
                }
            }
            for segment in row.timeline.iter().chain(row.activity.iter()) {
                if let crate::stream_accum::StreamSegment::Tool { ev } = segment {
                    collect(ev);
                }
            }
        }
        if ids.is_empty() {
            return false;
        }
        let (api_host, api_port) = (s.api_host.clone(), s.api_port);
        // One-shot server flag read (canonical `full_codemode` host hook).
        if s.full_codemode.is_none() {
            if let Ok(flags) =
                crate::transport::get_json(&api_host, api_port, "/api/experimental/flag")
            {
                s.full_codemode = flags
                    .get("data")
                    .and_then(|data| data.get("full_codemode"))
                    .and_then(serde_json::Value::as_bool);
            }
        }
        let mut changed = false;
        for id in ids {
            let known = s.shell_follow.get(&id).cloned().unwrap_or_default();
            if known.cursor > 0 && !known.running {
                continue;
            }
            let Ok(page) = crate::transport::get_json(
                &api_host,
                api_port,
                &format!("/api/shell/{id}/output?cursor={}&limit=65536", known.cursor),
            ) else {
                continue;
            };
            let text = page
                .get("output")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_string();
            let cursor = page.get("cursor").and_then(serde_json::Value::as_u64);
            let size = page.get("size").and_then(serde_json::Value::as_u64);
            let entry = s.shell_follow.entry(id.clone()).or_default();
            if !text.is_empty() {
                entry.output.push_str(&text);
                changed = true;
            }
            if let Some(cursor) = cursor {
                entry.cursor = cursor;
            }
            entry.running = matches!((entry.cursor, size), (cursor, Some(size)) if cursor < size);
            if entry.cursor >= size.unwrap_or(0) {
                // Caught up: the record is the running truth.
                if let Ok(record) =
                    crate::transport::get_json(&api_host, api_port, &format!("/api/shell/{id}"))
                {
                    let running =
                        record.get("status").and_then(serde_json::Value::as_str) == Some("running");
                    if running != entry.running {
                        entry.running = running;
                        changed = true;
                    }
                }
            }
        }
        changed
    }
}

/// Mirror the Stark queue (`queue.items`) into the canonical inbox the
/// timeline renders pending prompts from. Rebuilt only when the queue
/// signature changes; ids are the client-minted admission ids the server
/// keeps, so delivery lands on the same canonical row.
pub fn sync_canonical_inbox(s: &mut RuneTranscriptState) {
    let sig: Vec<(String, String, String)> = s
        .queue
        .items
        .iter()
        .map(|item| (item.id.clone(), item.text.clone(), item.delivery.clone()))
        .collect();
    if s.inbox_sig == sig {
        return;
    }
    s.inbox_sig = sig;
    if s.queue.items.is_empty() {
        s.canonical_inbox = None;
        return;
    }
    let mut inbox = opencode_kit::model::Inbox::default();
    inbox.synced = true;
    inbox.items = s
        .queue
        .items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let id = if item.id.is_empty() {
                format!("queue-{index}")
            } else {
                item.id.clone()
            };
            let delivery = if item.delivery.is_empty() {
                if item.kind == "follow_up" {
                    "queue"
                } else {
                    "steer"
                }
            } else {
                item.delivery.as_str()
            };
            opencode_kit::model::parse_inbox_item(&serde_json::json!({
                "id": id,
                "type": "user",
                "delivery": delivery,
                "payload": { "text": item.text },
            }))
        })
        .collect();
    s.canonical_inbox = Some(inbox);
}

/// Refresh parent delegation map from the subagents endpoint. Called from the
/// shell poll so trace cards show Running while the child runs, not Completed
/// on tool Done. Mirrors opencode-rune `running_subagents` filtering.
pub fn poll_child_runs(s: &mut RuneTranscriptState) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = s;
        return false;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if s.chat_id.trim().is_empty() {
            return false;
        }
        let parent_chat = s.chat_id.clone();
        let workspace_id = s.workspace_id.clone();
        let api_host = s.api_host.clone();
        let api_port = s.api_port;
        let list = crate::transport::get_json(
            &api_host,
            api_port,
            &format!("/api/workspaces/{workspace_id}/chats/{parent_chat}/subagents"),
        )
        .ok()
        .and_then(|v| v.get("subagents").cloned())
        .and_then(|arr| arr.as_array().cloned())
        .unwrap_or_default();
        if list.is_empty() {
            return false;
        }
        let mut changed = false;
        for item in list {
            let Some(child_id) = item.get("child_id").and_then(|c| c.as_str()) else {
                continue;
            };
            let status = item
                .get("status")
                .and_then(|st| st.as_str())
                .unwrap_or("unknown")
                .to_string();
            let running = matches!(status.as_str(), "running" | "queued" | "starting");
            // Also consider active run endpoint as live truth.
            let active_running = crate::transport::get_json(
                &api_host,
                api_port,
                &format!("/api/runs/active?chat_id={child_id}"),
            )
            .ok()
            .and_then(|v| v.get("running").and_then(|r| r.as_bool()))
            .unwrap_or(false);
            let running = running || active_running;
            let entry = (running, status);
            if s.child_runs.get(child_id) != Some(&entry) {
                s.child_runs.insert(child_id.to_string(), entry);
                changed = true;
            }
            // Keep open drill in sync.
            if let Some(drill) = s.active_subagent.as_mut() {
                if drill.child_id == child_id && drill.child_running != running {
                    drill.child_running = running;
                    changed = true;
                }
            }
        }
        changed
    } // cfg(not wasm)
}

impl HomeRows {
    fn new(rows: &[RowData]) -> Self {
        // `normalizeError`: trim, collapse whitespace, lowercase.
        fn normalize(text: &str) -> String {
            text.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase()
        }
        let errors: Vec<String> = rows
            .iter()
            .filter(|r| r.role == "error" && !raw_of(r).trim().is_empty())
            .map(|r| normalize(raw_of(r)))
            .collect();
        let mut visible = vec![true; rows.len()];
        for (i, r) in rows.iter().enumerate() {
            if crate::stream_presentation::is_internal_transport(raw_of(r)) {
                visible[i] = false;
                continue;
            }
            if r.role != "agent" || raw_of(r).trim().is_empty() || errors.is_empty() {
                continue;
            }
            let text = normalize(raw_of(r));
            if errors.iter().any(|e| e == &text) {
                visible[i] = false;
                continue;
            }
            if let Some(rest) = text.strip_prefix("error:") {
                let rest = rest.trim();
                if errors.iter().any(|e| {
                    e.contains(rest) || text.contains(e.trim_start_matches("error:").trim())
                }) {
                    visible[i] = false;
                }
            }
        }
        let mut dividers = vec![None; rows.len()];
        let mut retry_prompts = vec![String::new(); rows.len()];
        let mut previous_day = String::new();
        let mut last_user = String::new();
        for i in 0..rows.len() {
            if !visible[i] {
                continue;
            }
            if rows[i].role == "user" && !raw_of(&rows[i]).trim().is_empty() {
                last_user = raw_of(&rows[i]).to_string();
            }
            retry_prompts[i] = last_user.clone();
            let day = day_key(&rows[i].at);
            if !day.is_empty() && day != previous_day {
                dividers[i] = Some(day_label(&rows[i].at));
            }
            previous_day = day;
        }
        Self {
            visible,
            dividers,
            retry_prompts,
        }
    }
}

fn home_ink(hex: &'static str) -> rune::Color {
    rune::color::hex(hex).unwrap_or(rune::Color::BLACK)
}

fn home_rgba(r: f32, g: f32, b: f32, a: f32) -> rune::Color {
    // Rune `Color` is linear RGB; CSS/the reference UI values here are sRGB.
    fn linear(c: f32) -> f32 {
        let c = c / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }
    rune::Color {
        r: linear(r),
        g: linear(g),
        b: linear(b),
        a,
    }
}

/// Home message type scale: 15.5pt at the reference UI's `leading-[1.85]`.
fn home_body_style() -> rune::tok::TextStyle {
    let mut style = rune::tok::TextStyle::new(15.5, 400.0);
    style.line_height = 15.5 * 1.85;
    style
}

/// Lucide `Copy` at a 24-unit box.
pub(crate) fn home_icon_copy(size: f32, color: rune::Color) -> rune::Shape {
    let p = rune::Path::new()
        .move_to([10.0, 8.0])
        .line_to([20.0, 8.0])
        .cubic_to([21.1, 8.0], [22.0, 8.9], [22.0, 10.0])
        .line_to([22.0, 20.0])
        .cubic_to([22.0, 21.1], [21.1, 22.0], [20.0, 22.0])
        .line_to([10.0, 22.0])
        .cubic_to([8.9, 22.0], [8.0, 21.1], [8.0, 20.0])
        .line_to([8.0, 10.0])
        .cubic_to([8.0, 8.9], [8.9, 8.0], [10.0, 8.0])
        .close()
        .move_to([4.0, 16.0])
        .cubic_to([2.9, 16.0], [2.0, 15.1], [2.0, 14.0])
        .line_to([2.0, 4.0])
        .cubic_to([2.0, 2.9], [2.9, 2.0], [4.0, 2.0])
        .line_to([14.0, 2.0])
        .cubic_to([15.1, 2.0], [16.0, 2.9], [16.0, 4.0]);
    rune::Shape::new()
        .stroke_path(&p, crate::lucide_stroke(size), rune::LineCap::Round, color)
        .view_box(24.0, 24.0)
}

/// Lucide `ArrowDown` at a 24-unit box (jump-to-latest pill).
fn home_icon_arrow_down(size: f32, color: rune::Color) -> rune::Shape {
    let p = rune::Path::new()
        .move_to([12.0, 5.0])
        .line_to([12.0, 19.0])
        .move_to([19.0, 12.0])
        .line_to([12.0, 19.0])
        .line_to([5.0, 12.0]);
    rune::Shape::new()
        .stroke_path(&p, crate::lucide_stroke(size), rune::LineCap::Round, color)
        .view_box(24.0, 24.0)
}

/// Lucide `RotateCcw` at a 24-unit box (rewind / retry).
pub(crate) fn home_icon_rotate(size: f32, color: rune::Color) -> rune::Shape {
    const K: f32 = 4.971;
    let p = rune::Path::new()
        .move_to([12.0, 3.0])
        .cubic_to([12.0 + K, 3.0], [21.0, 12.0 - K], [21.0, 12.0])
        .cubic_to([21.0, 12.0 + K], [12.0 + K, 21.0], [12.0, 21.0])
        .cubic_to([12.0 - K, 21.0], [3.0, 12.0 + K], [3.0, 12.0])
        .cubic_to([3.0, 9.9], [3.8, 7.8], [5.2, 6.2])
        .move_to([3.0, 3.0])
        .line_to([3.0, 8.0])
        .line_to([8.0, 8.0]);
    rune::Shape::new()
        .stroke_path(&p, crate::lucide_stroke(size), rune::LineCap::Round, color)
        .view_box(24.0, 24.0)
}

/// Lucide `CircleAlert` at a 24-unit box.
fn home_icon_alert(size: f32, color: rune::Color) -> rune::Shape {
    let circle = rune::Path::new()
        .move_to([12.0, 2.0])
        .cubic_to([17.5, 2.0], [22.0, 6.5], [22.0, 12.0])
        .cubic_to([22.0, 17.5], [17.5, 22.0], [12.0, 22.0])
        .cubic_to([6.5, 22.0], [2.0, 17.5], [2.0, 12.0])
        .cubic_to([2.0, 6.5], [6.5, 2.0], [12.0, 2.0])
        .close();
    rune::Shape::new()
        .stroke_path(
            &circle,
            crate::lucide_stroke(size),
            rune::LineCap::Round,
            color,
        )
        .line(
            [12.0, 8.0],
            [12.0, 12.0],
            crate::lucide_stroke(size),
            rune::LineCap::Round,
            color,
        )
        .line(
            [12.0, 16.0],
            [12.01, 16.0],
            crate::lucide_stroke(size),
            rune::LineCap::Round,
            color,
        )
        .view_box(24.0, 24.0)
}

/// `chat-date-divider`: hairlines fading from the edges + uppercase pill.
fn home_divider(label: &str) -> El {
    let line = || {
        rune::el().grow(1.0).h(1.0).linear_gradient(
            std::f32::consts::FRAC_PI_2,
            [
                (0.0, home_ink("#ffffff00")),
                (0.5, home_ink("#ffffff12")),
                (1.0, home_ink("#ffffff00")),
            ],
        )
    };
    row()
        .w_full()
        .items_center()
        .gap(10.0)
        .mt(6.0)
        .mb(18.0)
        .child(line())
        .child(
            text(label.to_ascii_uppercase())
                .font({
                    let mut style = rune::tok::TextStyle::new(9.0, 600.0);
                    style.line_height = 13.5;
                    // `.chat-date-label` `letter-spacing: .05em`.
                    style.tracking = 0.45;
                    style
                })
                .color(home_ink("#5f5f68"))
                .px(8.0)
                .py(2.0)
                .radius(999.0)
                .border(1.0, home_ink("#ffffff0f"))
                .border_layout()
                .fill(home_ink("#ffffff05")),
        )
        .child(line())
}

fn home_user_row<S: TranscriptHost + 'static>(s: &S, which: Thread, r: &RowData, max_w: f32) -> El {
    let stamp = clock(&r.at);
    let copied = s.thread(which).copied_messages.contains_key(&r.key);
    let armed = s.thread(which).rewind_armed.contains_key(&r.key);
    let forking = s.thread(which).fork_busy.as_deref() == Some(r.key.as_str());
    let mut bubble = col()
        .key(format!("{}-bubble", r.key))
        .radius(14.0)
        .linear_gradient(
            145.0_f32.to_radians(),
            [
                (0.0, home_rgba(48.0, 48.0, 51.0, 0.92)),
                (1.0, home_rgba(35.0, 35.0, 38.0, 0.95)),
            ],
        )
        .border(1.0, home_ink("#ffffff17"))
        // `.user-message-premium`: inset top-light over the gradient.
        .box_shadow(crate::motion::inset_top_light(0.04))
        .border_layout()
        .px(16.0)
        .py(10.0)
        .max_w(max_w);
    if !r.body.trim().is_empty() {
        bubble = bubble.child(
            render_body_styled::<S>(s, which, &r.key, &r.body, "#e4e4e7", home_body_style())
                .pt(12.0)
                .pb(12.0),
        );
    }
    if let Some(attachments) = home_message_attachments::<S>(s, which, r) {
        bubble = bubble.child(attachments);
    }
    // Copy and rewind belong to user turns only; the whole message band is
    // the hover trigger, so the strip appears without aiming at the bubble.
    let mut actions = row()
        .key(format!("{}-actions", r.key))
        .w_full()
        .justify_end()
        .items_center()
        .gap(4.0)
        .mt(4.0)
        .pr(2.0)
        .group_opacity(0.0, 1.0);
    if !stamp.is_empty() {
        actions = actions.child(
            text(stamp)
                .key(format!("{}-time", r.key))
                .font({
                    let mut style = rune::tok::TextStyle::new(10.0, 400.0);
                    style.line_height = 15.0;
                    style
                })
                .color(home_ink("#52525b")),
        );
    }
    let copy_key = r.key.clone();
    let copy_text = raw_of(r).to_string();
    actions = actions.child(
        rune::el()
            .key(format!("{}-copy", r.key))
            .role("button")
            .focusable(true)
            .label(if copied { "Copied" } else { "Copy message" })
            .help(if copied { "Copied" } else { "Copy message" })
            .size(24.0, 24.0)
            .radius(6.0)
            .center()
            .hover(home_rgba(255.0, 255.0, 255.0, 0.07))
            .hover_group()
            .on_press(move |s: &mut S, tx: &mut rune::Tx| {
                copy_message(s, which, &copy_key, copy_text.clone(), tx);
            })
            .child(if copied {
                rune::el()
                    .size(12.0, 12.0)
                    .inert()
                    .shape(crate::lucide_check(12.0, 2.0, home_ink("#34d399")))
            } else {
                crate::motion::hover_icon(
                    12.0,
                    home_icon_copy(12.0, home_ink("#52525b")),
                    home_icon_copy(12.0, home_ink("#d4d4d8")),
                )
            }),
    );
    // Fork sits between copy and rewind, the reference timeline's order. It
    // branches the chat before this prompt and returns the prompt to the new
    // chat's composer; the shell opens it on the next poll.
    let fork_key = r.key.clone();
    actions = actions.child(
        rune::el()
            .key(format!("{}-fork", r.key))
            .role("button")
            .focusable(true)
            .label(if forking {
                "Forking session"
            } else {
                "Fork from this message"
            })
            .help(if forking {
                "Forking…"
            } else {
                "Fork from this message"
            })
            .disabled(forking)
            .size(24.0, 24.0)
            .radius(6.0)
            .center()
            .opacity(if forking { 0.45 } else { 1.0 })
            .hover(home_rgba(255.0, 255.0, 255.0, 0.07))
            .hover_group()
            .on_press(move |s: &mut S| {
                crate::session_history::start_fork(s.thread_mut(which), fork_key.clone());
            })
            .child(crate::motion::hover_icon(
                12.0,
                crate::icons::git_branch(12.0, home_ink("#52525b")),
                crate::icons::git_branch(12.0, home_ink("#d4d4d8")),
            )),
    );
    if armed {
        let rewind_key = r.key.clone();
        let rewind_attachments = r.attachments.clone();
        actions = actions.child(
            row()
                .key(format!("{}-rewind", r.key))
                .role("button")
                .focusable(true)
                .label("Confirm rewind")
                .items_center()
                .gap(4.0)
                .h(24.0)
                .px(8.0)
                .radius(6.0)
                .fill(home_rgba(239.0, 68.0, 68.0, 0.15))
                // The reference UI's confirm button has no hover state of its own.
                .on_press(move |s: &mut S, _tx: &mut rune::Tx| {
                    start_rewind(
                        s.thread_mut(which),
                        rewind_key.clone(),
                        rewind_attachments.clone(),
                    );
                })
                .child(
                    rune::el()
                        .size(11.0, 11.0)
                        .inert()
                        .shape(home_icon_rotate(11.0, home_ink("#fca5a5"))),
                )
                .child(
                    text("Rewind?".to_string())
                        .font({
                            let mut style = rune::tok::TextStyle::new(10.0, 600.0);
                            style.line_height = 15.0;
                            style
                        })
                        .color(home_ink("#fca5a5")),
                ),
        );
    } else {
        let rewind_key = r.key.clone();
        actions = actions.child(
            rune::el()
                .key(format!("{}-rewind", r.key))
                .role("button")
                .focusable(true)
                .label("Rewind to this message")
                .focus_ring(2.0, 2.0, home_rgba(255.0, 255.0, 255.0, 0.7))
                .size(24.0, 24.0)
                .radius(6.0)
                .center()
                .hover(home_rgba(239.0, 68.0, 68.0, 0.1))
                .hover_group()
                .on_press(move |s: &mut S, tx: &mut rune::Tx| {
                    arm_rewind(s, which, &rewind_key, tx);
                })
                .child(crate::motion::hover_icon(
                    12.0,
                    home_icon_rotate(12.0, home_ink("#52525b")),
                    home_icon_rotate(12.0, home_ink("#fca5a5")),
                )),
        );
    }
    col()
        .key(format!("{}-group", r.key))
        .w_full()
        .mb(24.0)
        .hover_group()
        .child(row().w_full().justify_end().child(bubble))
        .child(actions)
}

fn home_agent_row<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    r: &RowData,
    live: bool,
    _retry_prompt: &str,
) -> El {
    let streaming = r.is_streaming || (live && r.accum.is_some());
    let presentation = if let Some(acc) = &r.accum {
        crate::stream_presentation::present_stream(&acc.segments, &acc.text, true, &[])
    } else if r.final_text.is_empty() && r.activity.is_empty() {
        // Seed/demo rows carry only `body` (no cached presentation).
        crate::stream_presentation::present_stream(&r.timeline, &r.body, false, &[])
    } else {
        crate::stream_presentation::Presentation {
            final_text: r.final_text.clone(),
            activity: r.activity.clone(),
        }
    };
    let final_text = presentation.final_text;
    let activity = presentation.activity;
    let retry = r.accum.as_ref().and_then(|acc| acc.retry.as_ref());
    let live_status = r.accum.as_ref().and_then(|acc| acc.status.as_ref());
    let mut group = col()
        .key(format!("{}-group", r.key))
        .w_full()
        .mb(24.0)
        .hover_group();

    if !r.agent_name.is_empty() {
        group = group.child(
            text(r.agent_name.to_uppercase())
                .key(format!("{}-agent-name", r.key))
                .font({
                    let mut style = rune::tok::TextStyle::new(11.0, 700.0);
                    style.line_height = 16.5;
                    style.tracking = 0.55;
                    style
                })
                .color(home_ink("#71717a"))
                .mb(6.0),
        );
    }

    if streaming {
        if let Some(retry) = retry {
            group = group.child(activity::retry_status(&r.key, retry));
        }
        if let Some(status) = live_status {
            group = group.child(activity::live_compaction_status(&r.key, status));
        }
        if !activity.is_empty() {
            let runs = vec![TurnRun {
                activity: activity.clone(),
                final_text: String::new(),
                duration: "active".to_string(),
                agent_name: r.agent_name.clone(),
                stopped: false,
            }];
            group = group.child(activity::turn_timeline::<S>(
                s, which, &r.key, &runs, true, r,
            ));
        }
        if let Some(cards) =
            activity::live_delegation_cards::<S>(s, which, r, &activity, &s.thread(which).hover)
        {
            group = group.child(cards);
        }
    } else if r.show_trace {
        group = group.child(activity::trace_accordion::<S>(s, which, r));
    }

    if !final_text.trim().is_empty() && !r.hide_body {
        if !streaming && r.show_trace {
            group = group.child(
                text("FINAL RESPONSE".to_string())
                    .key(format!("{}-kicker", r.key))
                    .font({
                        let mut style = rune::tok::TextStyle::new(10.0, 700.0);
                        style.line_height = 15.0;
                        style.tracking = 0.8;
                        style
                    })
                    .color(home_ink("#8d9099"))
                    .mb(5.0),
            );
        }
        let response = if streaming {
            md_render::render_body_streaming::<S>(
                s,
                which,
                &r.key,
                &final_text,
                "#e4e4e7",
                home_body_style(),
            )
        } else {
            render_body_styled::<S>(s, which, &r.key, &final_text, "#e4e4e7", home_body_style())
        }
        .pt(12.0)
        // The reference UI's `.agent-message-response` ends after the last block's
        // own bottom margin (`mb-12`/`mb-20`), not at the final glyph.
        .pb(md_render::last_margin(&final_text));
        group = group.child(response);
        if streaming {
            group = group.child(
                text("▍".to_string())
                    .key(format!("{}-caret", r.key))
                    .font(home_body_style())
                    .color(home_ink("#a1a1aa"))
                    .ml(1.0)
                    .looping(rune::LoopSpec::cycle(crate::motion::CARET)),
            );
        }
    }

    // File summary panel (`MessageBubble.ArtifactSummary`): live rows read
    // The accumulator's copy, completed rows the persisted metadata.
    let artifacts = r
        .accum
        .as_ref()
        .and_then(|acc| acc.artifacts.as_ref())
        .and_then(crate::chats::RunArtifacts::from_json)
        .or_else(|| r.artifacts.clone());
    if let Some(art) = artifacts {
        if !art.is_empty() {
            group = group.child(artifact_panel::<S>(s, which, &r.key, &art));
        }
    }

    // One status lane for the whole live turn: radar + Working / Thinking /
    // Waiting for output / Delegating agent / Retrying / Compacting, with a
    // paint-only shimmer. Legacy demo rows without an accumulator get
    // "Working" too. While the turn's last row is a thought, that row owns
    // "Thinking"; upstream suppresses the lane there instead of saying it
    // twice.
    let live_thought = activity
        .last()
        .is_some_and(|segment| matches!(segment, StreamSegment::Reasoning { .. }));
    if (streaming || live) && !live_thought {
        group = group.child(activity::live_status_lane(r));
    }

    if !streaming {
        let mono = {
            let mut style = rune::tok::TextStyle::new(10.5, 400.0).mono();
            // `.agent-message-footer`: text-[10.5px] at leading 1.5.
            style.line_height = 15.75;
            style
        };
        // Tokens, time and copy share one left-aligned strip. It stays
        // invisible at rest (but occupies its line) and fades in with the
        // row's hover; agents offer copy only.
        let mut footer = row()
            .key(format!("{}-footer", r.key))
            .w_full()
            .items_center()
            .gap(10.0)
            .mt(8.0)
            .group_opacity(0.0, 1.0);
        if r.has_usage {
            footer = footer
                .child(
                    text(format!("↑{}", thousands(r.tokens_in)))
                        .key(format!("{}-in", r.key))
                        .font(mono)
                        .color(home_ink("#52525b")),
                )
                .child(
                    text(format!("↓{}", thousands(r.tokens_out)))
                        .key(format!("{}-out", r.key))
                        .font(mono)
                        .color(home_ink("#52525b")),
                );
            let stamp = clock(&r.at);
            if !stamp.is_empty() {
                footer = footer.child(
                    text(stamp)
                        .key(format!("{}-time", r.key))
                        .font(mono)
                        .color(home_ink("#52525b")),
                );
            }
        }
        footer = footer.child(agent_copy_action::<S>(s, which, r, &final_text));
        group = group.child(footer);
    }
    group
}

/// Undo pill state per artifact row is `ArtifactUndo` (`idle` = absent).
/// Starts `POST /runs/{id}/undo` on a worker thread; the result lands in
/// `artifact_undo_inbox` for the poll hook (rewind pattern: explicit press,
/// async result, no faked latency).
pub fn start_artifact_undo(s: &mut RuneTranscriptState, row_key: &str, run_id: &str) {
    let run_id = run_id.trim().to_string();
    if run_id.is_empty() {
        return;
    }
    if s.artifact_undo
        .get(row_key)
        .is_some_and(|st| matches!(st, ArtifactUndo::Working | ArtifactUndo::Undone))
    {
        return;
    }
    s.artifact_undo
        .insert(row_key.to_string(), ArtifactUndo::Working);
    let (tx, rx) = std::sync::mpsc::channel();
    s.artifact_undo_inbox = Some(rx);
    let key = row_key.to_string();
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let result = crate::transport::fetch_send(
            "POST",
            &format!("/api/runs/{run_id}/undo"),
            Some(&serde_json::json!({})),
        )
        .await
        .map(|v| {
            v.get("status")
                .and_then(|x| x.as_str())
                .unwrap_or("undone")
                .to_string()
        })
        .map_err(|e| e.to_string());
        let _ = tx.send((key, result));
    });
    #[cfg(not(target_arch = "wasm32"))]
    {
        let host = s.api_host.clone();
        let port = s.api_port;
        std::thread::spawn(move || {
            let result = crate::transport::send_json(
                &host,
                port,
                "POST",
                &format!("/api/runs/{run_id}/undo"),
                &serde_json::json!({}),
            )
            .map(|v| {
                v.get("status")
                    .and_then(|x| x.as_str())
                    .unwrap_or("undone")
                    .to_string()
            })
            .map_err(|e| e.to_string());
            let _ = tx.send((key, result));
        });
    }
}

/// Drain the undo inbox: `conflict` stays visible, anything else marks the
/// run undone; transport failures re-arm the pill (`Failed` → label back to
/// `Undo`, like the reference UI's `error` fallthrough).
pub fn poll_artifact_undo(s: &mut RuneTranscriptState) -> bool {
    let Some(rx) = s.artifact_undo_inbox.as_ref() else {
        return false;
    };
    let mut changed = false;
    while let Ok((key, result)) = rx.try_recv() {
        match result {
            Ok(status) => {
                s.artifact_undo.insert(
                    key,
                    if status == "conflict" {
                        ArtifactUndo::Conflict
                    } else {
                        ArtifactUndo::Undone
                    },
                );
            }
            Err(_) => {
                s.artifact_undo.insert(key, ArtifactUndo::Failed);
            }
        }
        changed = true;
    }
    if changed {
        s.artifact_undo_inbox = None;
    }
    changed
}

/// Status glyph for one artifact file row (the reference UI `statusIcon`): plus for
/// added, minus for deleted, pencil for modified — Lucide strokes in the
/// summary's status colors.
fn artifact_status_icon(status: crate::chats::ArtifactStatus, size: f32) -> El {
    match status {
        crate::chats::ArtifactStatus::Added => {
            let p = rune::Path::new()
                .move_to([12.0, 5.0])
                .line_to([12.0, 19.0])
                .move_to([5.0, 12.0])
                .line_to([19.0, 12.0]);
            rune::el().size(size, size).inert().shape(
                rune::Shape::new()
                    .stroke_path(
                        &p,
                        crate::lucide_stroke(size),
                        rune::LineCap::Round,
                        home_ink("#86b99b"),
                    )
                    .view_box(24.0, 24.0),
            )
        }
        crate::chats::ArtifactStatus::Deleted => {
            let p = rune::Path::new().move_to([5.0, 12.0]).line_to([19.0, 12.0]);
            rune::el().size(size, size).inert().shape(
                rune::Shape::new()
                    .stroke_path(
                        &p,
                        crate::lucide_stroke(size),
                        rune::LineCap::Round,
                        home_ink("#c68f96"),
                    )
                    .view_box(24.0, 24.0),
            )
        }
        crate::chats::ArtifactStatus::Modified => rune::el()
            .size(size, size)
            .inert()
            .shape(crate::icons::pencil(size, home_ink("#a1a1aa"))),
    }
}

/// A right chevron that springs down when the file list expands.
fn rotating_artifact_chevron(size: f32, expanded: bool, color: rune::Color) -> El {
    rune::el()
        .size(size, size)
        .inert()
        .rotate(if expanded {
            std::f32::consts::FRAC_PI_2
        } else {
            0.0
        })
        .rotate_motion(crate::motion::ROTATE)
        .shape(artifact_chevron(size, false, color))
}

/// Disclosure chevron for "Show N more files" (rotates when expanded).
fn artifact_chevron(size: f32, down: bool, color: rune::Color) -> rune::Shape {
    let p = if down {
        rune::Path::new()
            .move_to([6.0, 9.0])
            .line_to([12.0, 15.0])
            .line_to([18.0, 9.0])
    } else {
        rune::Path::new()
            .move_to([9.0, 18.0])
            .line_to([15.0, 12.0])
            .line_to([9.0, 6.0])
    };
    rune::Shape::new()
        .stroke_path(&p, crate::lucide_stroke(size), rune::LineCap::Round, color)
        .view_box(24.0, 24.0)
}

/// File summary panel (`MessageBubble.ArtifactSummary`): header card with the
/// edited count, +/- totals and tests flag, Undo + Review actions, the file
/// list (first three + expander), and stats colors per status. Rune builds it
/// like `collapsible`: the expander swaps conditional content, no height
/// animation.
pub(crate) fn artifact_panel<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    row_key: &str,
    art: &crate::chats::RunArtifacts,
) -> El {
    let t = s.thread(which);
    let expanded = t.expanded_artifacts.contains(row_key);
    let undo = t
        .artifact_undo
        .get(row_key)
        .copied()
        .unwrap_or(ArtifactUndo::Working);
    let undo_idle = !t.artifact_undo.contains_key(row_key);
    let undo_label = match (undo_idle, undo) {
        (true, _) => "Undo",
        (false, ArtifactUndo::Working) => "Undoing…",
        (false, ArtifactUndo::Undone) => "Undone",
        (false, ArtifactUndo::Conflict) => "Conflict",
        (false, ArtifactUndo::Failed) => "Undo",
    };
    // The pill is disabled without a run id or while working/undone (the reference UI
    // mirrors `disabled` onto the same conditions).
    let undo_enabled = !art.run_id.is_empty()
        && !matches!(
            (undo_idle, undo),
            (false, ArtifactUndo::Working | ArtifactUndo::Undone)
        );
    let undo_run = art.run_id.clone();
    let undo_key = row_key.to_string();
    let mut undo_btn = row()
        .key(format!("{row_key}-artifact-undo"))
        .role("button")
        .focusable(true)
        .label(format!("{undo_label} this run"))
        .focus_ring(2.0, 2.0, home_rgba(255.0, 255.0, 255.0, 0.7))
        .items_center()
        .gap(6.0)
        .px(12.0)
        .py(6.0)
        .radius(999.0)
        .border(1.0, home_rgba(255.0, 255.0, 255.0, 0.12))
        .border_layout()
        .font(rune::tok::TextStyle::new(11.5, 600.0))
        .color(if undo_enabled {
            home_ink("#e4e4e7")
        } else {
            home_ink("#5b5b63")
        })
        .child(
            text(undo_label)
                .font(rune::tok::TextStyle::new(11.5, 600.0))
                .color(if undo_enabled {
                    home_ink("#e4e4e7")
                } else {
                    home_ink("#5b5b63")
                }),
        )
        .child(rune::el().size(15.0, 15.0).inert().shape(home_icon_rotate(
            15.0,
            if undo_enabled {
                home_ink("#e4e4e7")
            } else {
                home_ink("#5b5b63")
            },
        )));
    if undo_enabled {
        undo_btn = undo_btn
            .hover(home_rgba(255.0, 255.0, 255.0, 0.06))
            .on_press(move |s: &mut S| {
                start_artifact_undo(s.thread_mut(which), &undo_key, &undo_run);
            });
    }
    let review_key = row_key.to_string();
    let visible: Vec<(usize, &crate::chats::ArtifactFile)> = art
        .files
        .iter()
        .enumerate()
        .take(if expanded { art.files.len() } else { 3 })
        .collect();
    let hidden = art.files.len().saturating_sub(visible.len());
    let mut list = col()
        .key(format!("{row_key}-artifact-files"))
        .gap(2.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], home_rgba(255.0, 255.0, 255.0, 0.08))
        .border_layout()
        .px(10.0)
        .pt(7.0)
        .pb(8.0);
    for (i, file) in visible {
        list = list.child(
            row()
                .key(format!("{row_key}-artifact-file-{i}"))
                .w_full()
                .items_center()
                .gap(7.0)
                .child(artifact_status_icon(file.status, 14.0))
                .child(
                    text(file.path.clone())
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate()
                        .font({
                            let mut style = rune::tok::TextStyle::new(10.0, 400.0).mono();
                            style.line_height = 15.0;
                            style
                        })
                        .color(home_ink("#9ea1aa")),
                )
                .child(
                    row()
                        .items_center()
                        .gap(3.0)
                        .child(
                            text(format!("+{}", file.additions))
                                .font({
                                    let mut style = rune::tok::TextStyle::new(10.0, 400.0).mono();
                                    style.line_height = 15.0;
                                    style
                                })
                                .color(home_ink("#48d58b")),
                        )
                        .child(
                            text(format!("-{}", file.deletions))
                                .font({
                                    let mut style = rune::tok::TextStyle::new(10.0, 400.0).mono();
                                    style.line_height = 15.0;
                                    style
                                })
                                .color(home_ink("#ff6268")),
                        ),
                ),
        );
    }
    let mut card = col()
        .key(format!("{row_key}-artifacts"))
        .w_full()
        .max_w(620.0)
        .mt(14.0)
        .radius(13.0)
        .border(1.0, home_rgba(255.0, 255.0, 255.0, 0.13))
        .border_layout()
        .fill(home_ink("#1d1e20"))
        .child(
            row()
                .key(format!("{row_key}-artifact-top"))
                .w_full()
                .items_center()
                .gap(14.0)
                .px(17.0)
                .py(15.0)
                .min_h(88.0)
                .border_sides([0.0, 0.0, 1.0, 0.0], home_rgba(255.0, 255.0, 255.0, 0.1))
                .border_layout()
                .hover(home_rgba(255.0, 255.0, 255.0, 0.045))
                .child(
                    rune::el()
                        .key(format!("{row_key}-artifact-icon"))
                        .size(59.0, 59.0)
                        .radius(14.0)
                        .fill(home_ink("#111214"))
                        .center()
                        .child(
                            rune::el()
                                .size(22.0, 22.0)
                                .inert()
                                .shape(crate::lucide_file_text(22.0, home_ink("#aeb0b4"))),
                        ),
                )
                .child(
                    col()
                        .key(format!("{row_key}-artifact-heading"))
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(6.0)
                        .child(
                            text(format!(
                                "Edited {} file{}",
                                art.files.len(),
                                if art.files.len() == 1 { "" } else { "s" }
                            ))
                            .font(rune::tok::TextStyle::new(17.0, 600.0))
                            .color(home_ink("#f1f1f2")),
                        )
                        .child({
                            let mut totals = row().items_center().gap(7.0);
                            totals = totals
                                .child(
                                    text(format!("+{}", art.additions()))
                                        .font(rune::tok::TextStyle::new(16.0, 500.0))
                                        .color(home_ink("#48d58b")),
                                )
                                .child(
                                    text(format!("-{}", art.deletions()))
                                        .font(rune::tok::TextStyle::new(16.0, 500.0))
                                        .color(home_ink("#ff6268")),
                                );
                            if art.tests_passing {
                                totals = totals.child(
                                    row()
                                        .items_center()
                                        .gap(4.0)
                                        .ml(5.0)
                                        .child(rune::el().size(11.0, 11.0).inert().shape(
                                            crate::lucide_check(11.0, 2.0, home_ink("#92959a")),
                                        ))
                                        .child(
                                            text("Tests passed".to_string())
                                                .font(rune::tok::TextStyle::new(10.0, 400.0))
                                                .color(home_ink("#92959a")),
                                        ),
                                );
                            }
                            totals
                        }),
                )
                .child(
                    row()
                        .key(format!("{row_key}-artifact-actions"))
                        .items_center()
                        .gap(8.0)
                        .child(undo_btn)
                        .child(
                            text("Review".to_string())
                                .key(format!("{row_key}-artifact-review"))
                                .role("button")
                                .focusable(true)
                                .label("Review changed files")
                                .focus_ring(2.0, 2.0, home_rgba(255.0, 255.0, 255.0, 0.7))
                                .px(12.0)
                                .py(6.0)
                                .radius(8.0)
                                .font(rune::tok::TextStyle::new(11.5, 500.0))
                                .color(home_ink("#c7c8ce"))
                                .hover(home_rgba(255.0, 255.0, 255.0, 0.06))
                                .on_press(move |s: &mut S| {
                                    s.thread_mut(which).artifact_review = Some(review_key.clone());
                                }),
                        ),
                ),
        )
        .child(list);
    if !art.files.is_empty() && art.files.len() > 3 {
        let more_key = row_key.to_string();
        card = card.child(
            row()
                .key(format!("{row_key}-artifact-more"))
                .role("button")
                .focusable(true)
                .label(if expanded {
                    "Show fewer files"
                } else {
                    "Show more files"
                })
                .focus_ring(2.0, 2.0, home_rgba(255.0, 255.0, 255.0, 0.7))
                .w_full()
                .justify_center()
                .items_center()
                .gap(4.0)
                .py(8.0)
                .hover(home_rgba(255.0, 255.0, 255.0, 0.045))
                .on_press(move |s: &mut S| {
                    let t = s.thread_mut(which);
                    if !t.expanded_artifacts.remove(&more_key) {
                        t.expanded_artifacts.insert(more_key.clone());
                    }
                })
                .child(
                    text(if expanded {
                        "Show less".to_string()
                    } else {
                        format!(
                            "Show {hidden} more file{}",
                            if hidden == 1 { "" } else { "s" }
                        )
                    })
                    .font(rune::tok::TextStyle::new(11.5, 500.0))
                    .color(home_ink("#8a8a93")),
                )
                .child(rotating_artifact_chevron(
                    15.0,
                    expanded,
                    home_ink("#777983"),
                )),
        );
    }
    card
}

/// Review modal for one artifact panel (`artifact-review-*`): header plus a
/// per-file section with status, stats and the unified diff (`DiffView`
/// port). Mounted at the transcript root like the voice overlay — Rune
/// `dialog` layer rule, backdrop/Esc dismiss via `modal`.
fn artifact_review_overlay<S: TranscriptHost + 'static>(
    s: &RuneTranscriptState,
    which: Thread,
) -> El {
    let Some(key) = s.artifact_review.clone() else {
        return col().key("artifact-review-empty");
    };
    // Title/count come from the data snapshot; file sections render through
    // The host (diff copy buttons resolve there), so the scroll body is a
    // `virtual_rows` stack — direct child of the viewport, Rune `collapsible`
    // rule for conditional content.
    let file_total = s
        .rows
        .iter()
        .find(|r| r.key == key)
        .and_then(|r| r.artifacts.as_ref())
        .map(|art| art.files.len())
        .or_else(|| {
            s.active_subagent.as_ref().and_then(|d| {
                d.rows
                    .iter()
                    .find(|r| r.key == key)
                    .and_then(|r| r.artifacts.as_ref())
                    .map(|art| art.files.len())
            })
        })
        .unwrap_or(0);
    let body: El = if file_total == 0 {
        col()
            .key("artifact-review-body")
            .w_full()
            .center()
            .py(24.0)
            .child(
                text("No changed files to review.".to_string())
                    .font(rune::tok::TextStyle::new(12.0, 400.0))
                    .color(home_ink("#71717a")),
            )
    } else {
        col()
            .key("artifact-review-body")
            .w_full()
            .growth(GrowthSpec::default())
            .selection_group(true)
            .virtual_rows(
                file_total,
                240.0,
                move |s: &S, i| {
                    let path = s
                        .thread(which)
                        .rows
                        .iter()
                        .find(|r| {
                            s.thread(which).artifact_review.as_deref() == Some(r.key.as_str())
                        })
                        .and_then(|r| r.artifacts.as_ref())
                        .and_then(|art| art.files.get(i))
                        .map(|f| f.path.clone())
                        .or_else(|| {
                            s.thread(which).active_subagent.as_ref().and_then(|d| {
                                d.rows
                                    .iter()
                                    .find(|r| {
                                        s.thread(which).artifact_review.as_deref()
                                            == Some(r.key.as_str())
                                    })
                                    .and_then(|r| r.artifacts.as_ref())
                                    .and_then(|art| art.files.get(i))
                                    .map(|f| f.path.clone())
                            })
                        })
                        .unwrap_or_default();
                    Cow::Owned(format!("artifact-review-file-{i}-{path}"))
                },
                move |s: &S, i| {
                    let t = s.thread(which);
                    let file = t
                        .rows
                        .iter()
                        .find(|r| t.artifact_review.as_deref() == Some(r.key.as_str()))
                        .and_then(|r| r.artifacts.as_ref())
                        .and_then(|art| art.files.get(i).cloned())
                        .or_else(|| {
                            t.active_subagent.as_ref().and_then(|d| {
                                d.rows
                                    .iter()
                                    .find(|r| t.artifact_review.as_deref() == Some(r.key.as_str()))
                                    .and_then(|r| r.artifacts.as_ref())
                                    .and_then(|art| art.files.get(i).cloned())
                            })
                        });
                    let Some(file) = file else {
                        return col().key(format!("artifact-review-file-missing-{i}"));
                    };
                    col()
                        .key(format!("artifact-review-file-{i}"))
                        .w_full()
                        .gap(6.0)
                        .child(
                            row()
                                .items_center()
                                .gap(7.0)
                                .child(artifact_status_icon(file.status, 14.0))
                                .child(
                                    text(file.path.clone())
                                        .grow(1.0)
                                        .min_w(0.0)
                                        .truncate()
                                        .font({
                                            let mut style =
                                                rune::tok::TextStyle::new(12.0, 600.0).mono();
                                            style.line_height = 18.0;
                                            style
                                        })
                                        .color(home_ink("#e4e4e7")),
                                )
                                .child(
                                    text(format!("+{}", file.additions))
                                        .font(rune::tok::TextStyle::new(11.0, 400.0))
                                        .color(home_ink("#48d58b")),
                                )
                                .child(
                                    text(format!("-{}", file.deletions))
                                        .font(rune::tok::TextStyle::new(11.0, 400.0))
                                        .color(home_ink("#ff6268")),
                                ),
                        )
                        .child(md_render::render_diff::<S>(
                            s,
                            which,
                            &format!("artifact-review-diff-{i}"),
                            &file.diff,
                        ))
                },
            )
    };
    // Viewport-aware card: the reference UI's review modal is `min(860px,100%)` /
    // `min(760px,100vh-48px)`; the native card was a fixed 640px / 480px
    // scroll. Expand to the same caps (still a centered modal over the
    // chats-only transcript — no map/coding workspace takeover) so large
    // diffs use the viewport instead of a cramped box. Same Stark fill,
    // border, backdrop + Esc dismiss as before.
    let (win_w, win_h) = transcript_window();
    let card_max_w = (win_w - 48.0).clamp(280.0, 860.0);
    let card_max_h = (win_h - 48.0).clamp(320.0, 760.0);
    // Head (~60pt) + card padding (32pt) + gap (12pt) reserve before scroll.
    let scroll_max_h = (card_max_h - 110.0).max(200.0);
    rune::el()
        .key("artifact-review-overlay")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(rune::Color {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.7,
        })
        .center()
        .modal(true, move |s: &mut S| {
            s.thread_mut(which).artifact_review = None;
        })
        .child(
            col()
                .key("artifact-review-card")
                .w_full()
                .max_w(card_max_w)
                .max_h(card_max_h)
                .radius(16.0)
                .fill(home_ink("#141417"))
                .border(1.0, home_ink("#ffffff14"))
                .px(20.0)
                .pt(16.0)
                .pb(16.0)
                .gap(12.0)
                .child(
                    row()
                        .key("artifact-review-head")
                        .w_full()
                        .items_center()
                        .gap(10.0)
                        .child(
                            col()
                                .grow(1.0)
                                .min_w(0.0)
                                .gap(2.0)
                                .child(
                                    text("RUN REVIEW".to_string())
                                        .font({
                                            let mut style = rune::tok::TextStyle::new(10.0, 600.0);
                                            style.tracking = 1.4;
                                            style
                                        })
                                        .color(home_ink("#71717a")),
                                )
                                .child(
                                    text(format!(
                                        "Edited {} file{}",
                                        file_total,
                                        if file_total == 1 { "" } else { "s" }
                                    ))
                                    .key("artifact-review-title")
                                    .font(rune::tok::TextStyle::new(15.0, 600.0))
                                    .color(home_ink("#f1f1f2")),
                                ),
                        )
                        .child(
                            rune::el()
                                .key("artifact-review-close")
                                .size(16.0, 16.0)
                                .role("button")
                                .focusable(true)
                                .label("Close review")
                                .shape(crate::lucide_x(16.0, 2.0, home_ink("#8a8a93")))
                                .on_press(move |s: &mut S| {
                                    s.thread_mut(which).artifact_review = None;
                                }),
                        ),
                )
                .child(
                    col()
                        .key("artifact-review-scroll")
                        .w_full()
                        .grow(1.0)
                        .min_h(0.0)
                        .max_h(scroll_max_h)
                        .scroll(ScrollSpec {
                            stick_bottom: false,
                        })
                        .child(body),
                ),
        )
}

/// `toLocaleString()` token grouping (en-US): `1234` → `1,234`.
fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Agent copy action, placed in the footer beside the token/time strip.
/// Agents never offer rewind or retry here; their turn is already complete.
fn agent_copy_action<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    r: &RowData,
    response: &str,
) -> El {
    let copied = s.thread(which).copied_messages.contains_key(&r.key);
    let copy_text = response.to_string();
    let copy_key = r.key.clone();
    rune::el()
        .key(format!("{}-copy", r.key))
        .role("button")
        .focusable(true)
        .label(if copied {
            "Copied"
        } else {
            "Copy to clipboard"
        })
        .help(if copied {
            "Copied"
        } else {
            "Copy to clipboard"
        })
        .size(25.0, 25.0)
        .radius(6.0)
        .center()
        .hover(home_ink("#27272a"))
        .hover_group()
        .on_press(move |s: &mut S, tx: &mut rune::Tx| {
            copy_message(s, which, &copy_key, copy_text.clone(), tx);
        })
        .press_scale(0.96)
        .child(if copied {
            rune::el()
                .key(format!("{}-copy-check", r.key))
                .size(12.0, 12.0)
                .inert()
                .shape(crate::lucide_check(12.0, 2.0, home_ink("#34d399")))
        } else {
            crate::motion::hover_icon(
                12.0,
                home_icon_copy(12.0, home_ink("#71717a")),
                home_icon_copy(12.0, home_ink("#d4d4d8")),
            )
        })
}

/// `MessageBubble` system note (`.system-message-note`).
fn home_system_row(r: &RowData) -> El {
    col()
        .key(format!("{}-group", r.key))
        .w_full()
        .mb(24.0)
        .child(
            row()
                .key(format!("{}-note", r.key))
                .items_center()
                .gap(7.0)
                .mt(2.0)
                .px(9.0)
                .py(6.0)
                .radius(8.0)
                .border(1.0, home_rgba(255.0, 255.0, 255.0, 0.06))
                .border_layout()
                .fill(home_rgba(255.0, 255.0, 255.0, 0.018))
                .child(
                    rune::el()
                        .key(format!("{}-dot", r.key))
                        .size(5.0, 5.0)
                        .radius(2.5)
                        .fill(home_ink("#777780")),
                )
                .child(
                    text(r.body.clone())
                        .key(format!("{}-text", r.key))
                        .font({
                            let mut style = rune::tok::TextStyle::new(11.0, 400.0);
                            style.line_height = 15.4;
                            style
                        })
                        .color(home_ink("#777780")),
                ),
        )
}

fn home_error_row<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    r: &RowData,
    retry_prompt: &str,
) -> El {
    let copied = s.thread(which).copied_messages.contains_key(&r.key);
    let mut body_style = rune::tok::TextStyle::new(13.0, 400.0);
    body_style.line_height = 13.0 * 1.625;
    let body = text(r.body.clone())
        .key(format!("{}-error-text", r.key))
        .font(body_style)
        .wrap_anywhere()
        .color(home_rgba(252.0, 165.0, 165.0, 0.9));
    let retry_prompt = retry_prompt.to_string();
    let retry = row()
        .key(format!("{}-retry", r.key))
        .role("button")
        .focusable(true)
        .label("Retry")
        .items_center()
        .gap(4.0)
        .px(8.0)
        .py(4.0)
        .radius(6.0)
        .border(1.0, home_rgba(248.0, 113.0, 113.0, 0.15))
        .border_layout()
        .fill(home_rgba(248.0, 113.0, 113.0, 0.06))
        .on_press(move |s: &mut S, _tx: &mut rune::Tx| {
            stage_send_prompt(s.thread_mut(which), retry_prompt.clone());
        })
        .child(
            rune::el()
                .size(10.0, 10.0)
                .inert()
                .shape(home_icon_rotate(10.0, home_rgba(254.0, 202.0, 202.0, 0.9))),
        )
        .child(
            text("Retry".to_string())
                .font({
                    let mut style = rune::tok::TextStyle::new(10.0, 500.0);
                    style.line_height = 15.0;
                    style
                })
                .color(home_rgba(254.0, 202.0, 202.0, 0.9)),
        );
    let copy_key = r.key.clone();
    let copy_text = r.body.clone();
    let copy = row()
        .key(format!("{}-copy", r.key))
        .role("button")
        .focusable(true)
        .label(if copied { "Copied" } else { "Copy" })
        .items_center()
        .gap(4.0)
        .px(8.0)
        .py(4.0)
        .radius(6.0)
        .hover(home_rgba(255.0, 255.0, 255.0, 0.06))
        .on_press(move |s: &mut S, tx: &mut rune::Tx| {
            copy_message(s, which, &copy_key, copy_text.clone(), tx);
        })
        .child(rune::el().size(10.0, 10.0).inert().shape(if copied {
            crate::lucide_check(10.0, 2.0, home_ink("#34d399"))
        } else {
            home_icon_copy(10.0, home_ink("#71717a"))
        }))
        .child(
            text(if copied { "Copied" } else { "Copy" }.to_string())
                .font({
                    let mut style = rune::tok::TextStyle::new(10.0, 400.0);
                    style.line_height = 15.0;
                    style
                })
                .color(home_ink("#71717a")),
        );
    col()
        .key(format!("{}-group", r.key))
        .w_full()
        .mb(24.0)
        .child(
            row()
                .w_full()
                .gap(10.0)
                .py(4.0)
                .child(
                    rune::el()
                        .key(format!("{}-alert", r.key))
                        .size(15.0, 15.0)
                        .mt(3.0)
                        .inert()
                        .shape(home_icon_alert(15.0, home_rgba(248.0, 113.0, 113.0, 0.9))),
                )
                .child(
                    col().grow(1.0).min_w(0.0).child(body).child(
                        row()
                            .items_center()
                            .gap(4.0)
                            .mt(6.0)
                            .child(retry)
                            .child(copy),
                    ),
                ),
        )
}

/// Lucide `Square` at a 24-unit box.
fn home_icon_square(size: f32, color: rune::Color) -> rune::Shape {
    let p = rune::Path::new()
        .move_to([5.0, 3.0])
        .line_to([19.0, 3.0])
        .cubic_to([20.1, 3.0], [21.0, 3.9], [21.0, 5.0])
        .line_to([21.0, 19.0])
        .cubic_to([21.0, 20.1], [20.1, 21.0], [19.0, 21.0])
        .line_to([5.0, 21.0])
        .cubic_to([3.9, 21.0], [3.0, 20.1], [3.0, 19.0])
        .line_to([3.0, 5.0])
        .cubic_to([3.0, 3.9], [3.9, 3.0], [5.0, 3.0])
        .close();
    rune::Shape::new()
        .stroke_path(&p, crate::lucide_stroke(size), rune::LineCap::Round, color)
        .view_box(24.0, 24.0)
}

/// Lucide `Archive` at a 24-unit box.
fn home_icon_archive(size: f32, color: rune::Color) -> rune::Shape {
    let p = rune::Path::new()
        .move_to([3.0, 3.0])
        .line_to([21.0, 3.0])
        .line_to([21.0, 8.0])
        .line_to([3.0, 8.0])
        .close()
        .move_to([5.0, 8.0])
        .line_to([5.0, 19.0])
        .cubic_to([5.0, 20.1], [5.9, 21.0], [7.0, 21.0])
        .line_to([17.0, 21.0])
        .cubic_to([18.1, 21.0], [19.0, 20.1], [19.0, 19.0])
        .line_to([19.0, 8.0])
        .move_to([10.0, 12.0])
        .line_to([14.0, 12.0]);
    rune::Shape::new()
        .stroke_path(&p, crate::lucide_stroke(size), rune::LineCap::Round, color)
        .view_box(24.0, 24.0)
}

/// `SessionEventDivider` (`MessageBubble.tsx` + `.session-event*` CSS): the
/// hairline-framed "Session aborted / compacted" status row.
fn home_session_event<S: TranscriptHost + 'static>(
    s: &S,
    r: &RowData,
    which: Thread,
    retry_prompt: &str,
) -> El {
    let aborted = r.event == "aborted";
    let failed = r.event_status == "failed";
    // Upstream quiet-compaction outcome labels
    // (`ui.messagePart.compaction.*`): completed reads "Compacted";
    // failures name how they ended.
    let label = if aborted {
        "Session aborted".to_string()
    } else if failed {
        match r.event_error_type.as_str() {
            "aborted" => "Session compaction cancelled".to_string(),
            "compaction.interrupted" => "Session compaction interrupted".to_string(),
            _ => "Session compaction failed".to_string(),
        }
    } else {
        "Compacted".to_string()
    };
    let line = || {
        rune::el().grow(1.0).h(1.0).linear_gradient(
            std::f32::consts::FRAC_PI_2,
            [
                (0.0, home_rgba(255.0, 255.0, 255.0, 0.0)),
                (0.5, home_rgba(255.0, 255.0, 255.0, 0.09)),
                (1.0, home_rgba(255.0, 255.0, 255.0, 0.0)),
            ],
        )
    };
    let icon = if aborted {
        home_icon_square(10.0, home_ink("#a1a1aa"))
    } else {
        home_icon_archive(11.0, home_ink("#8b8b94"))
    };
    let icon_box = rune::el()
        .key(format!("{}-icon", r.key))
        .size(18.0, 18.0)
        .radius(6.0)
        .border(
            1.0,
            if aborted || failed {
                home_rgba(252.0, 211.0, 77.0, 0.2)
            } else {
                home_rgba(255.0, 255.0, 255.0, 0.08)
            },
        )
        .fill(if aborted || failed {
            home_rgba(252.0, 211.0, 77.0, 0.06)
        } else {
            home_rgba(255.0, 255.0, 255.0, 0.035)
        })
        .center()
        .inert()
        .child(rune::el().size(10.0, 10.0).inert().shape(icon));
    let expandable = !aborted && !failed && !r.event_summary.trim().is_empty();
    let expand_key = format!("cmp-{}", r.key);
    let expanded = expandable && s.thread(which).expanded_compactions.contains(&expand_key);
    let mut main = row()
        .key(format!("{}-main", r.key))
        .items_center()
        .gap(6.0)
        .shrink()
        .child(icon_box)
        .child(
            text(label)
                .font({
                    let mut style = rune::tok::TextStyle::new(10.5, 600.0);
                    style.line_height = 14.0;
                    // `.session-event-label` `letter-spacing: .01em`.
                    style.tracking = 0.105;
                    style
                })
                .color(if aborted {
                    home_ink("#e4c46a")
                } else if failed {
                    home_ink("#f0a6b1")
                } else {
                    home_ink("#a1a1a9")
                }),
        );
    if !aborted && !failed && (r.event_input > 0 || r.event_output > 0) {
        // Upstream usage line: "{{input}} in · {{output}} out" with Intl
        // compact numbers (only counts that were actually spent).
        let meta = format!(
            "{} in · {} out",
            crate::token_stats::compact(r.event_input),
            crate::token_stats::compact(r.event_output)
        );
        main = main.child(
            text(meta)
                .font({
                    let mut style = rune::tok::TextStyle::new(9.5, 400.0).mono();
                    style.line_height = 9.5;
                    style
                })
                .color(home_ink("#5f5f68")),
        );
    }
    if aborted {
        main = main.child(
            text("partial response kept".to_string())
                .font({
                    let mut style = rune::tok::TextStyle::new(9.5, 400.0).mono();
                    style.line_height = 9.5;
                    style
                })
                .color(home_ink("#5f5f68")),
        );
    }
    if aborted {
        let retry_prompt = retry_prompt.to_string();
        main = main.child(
            row()
                .key(format!("{}-retry", r.key))
                .role("button")
                .focusable(true)
                .label("Retry")
                .items_center()
                .gap(3.0)
                .ml(3.0)
                .px(6.0)
                .py(3.0)
                .radius(6.0)
                .border(1.0, home_rgba(255.0, 255.0, 255.0, 0.1))
                .border_layout()
                .fill(home_rgba(255.0, 255.0, 255.0, 0.04))
                .hover(home_rgba(255.0, 255.0, 255.0, 0.1))
                .on_press(move |s: &mut S, _tx: &mut rune::Tx| {
                    stage_send_prompt(s.thread_mut(which), retry_prompt.clone());
                })
                .child(
                    rune::el()
                        .size(10.0, 10.0)
                        .inert()
                        .shape(home_icon_rotate(10.0, home_ink("#cfcfd6"))),
                )
                .child(
                    text("Retry".to_string())
                        .font({
                            let mut style = rune::tok::TextStyle::new(9.0, 400.0);
                            style.line_height = 12.0;
                            style
                        })
                        .color(home_ink("#cfcfd6")),
                ),
        );
    }
    if expandable {
        let toggle_key = expand_key.clone();
        main = main
            .role("button")
            .focusable(true)
            .label("Toggle compaction summary")
            .on_press(move |s: &mut S| {
                let thread = s.thread_mut(which);
                if !thread.expanded_compactions.remove(&toggle_key) {
                    thread.expanded_compactions.insert(toggle_key.clone());
                }
            });
    }
    let divider = row()
        .key(format!("{}-session-event", r.key))
        .role("status")
        .live_region(rune::LiveRegion::Polite)
        .w_full()
        .items_center()
        .gap(10.0)
        .mt(10.0)
        .mb(24.0)
        .child(line())
        .child(main)
        .child(line());
    let mut out = col()
        .key(format!("{}-session-event-col", r.key))
        .w_full()
        .child(divider);
    if expanded {
        out = out.child(
            text(r.event_summary.trim().to_string())
                .key(format!("{}-summary", r.key))
                .font(rune::tok::TextStyle::new(12.0, 400.0))
                .color(home_ink("#a1a1a9"))
                .wrap_anywhere()
                .w_full()
                .mb(16.0),
        );
    }
    // Failed compactions carry the upstream error card (suppressed for
    // cancellations/interruptions, which the divider label already says).
    if failed
        && !r.event_error_message.is_empty()
        && !matches!(
            r.event_error_type.as_str(),
            "aborted" | "compaction.interrupted"
        )
    {
        out = out.child(
            row()
                .key(format!("{}-error", r.key))
                .w_full()
                .pt(10.0)
                .pb(10.0)
                .pl(10.0)
                .pr(12.0)
                .child(
                    rune::el()
                        .key("accent")
                        .pin(Some(0.0), Some(8.0), None, Some(8.0))
                        .w(2.0)
                        .radius(2.0)
                        .fill(home_ink("#fda4af")),
                )
                .child(
                    text(r.event_error_message.clone())
                        .font(rune::tok::TextStyle::new(12.0, 400.0))
                        .color(home_ink("#e4e4e7"))
                        .wrap_anywhere()
                        .w_full(),
                ),
        );
    }
    out
}

/// Which entrance a row gets the first time it appears. `None` once the row has
/// been seen, so a virtual remount or a history refresh cannot replay it.
fn row_entrance(
    row: &RowData,
    seen: &std::collections::HashSet<String>,
) -> Option<rune::Transition> {
    if seen.contains(&row.key) {
        return None;
    }
    // `MessageBubble.tsx` keys the class off the role only: a session event
    // that arrives as an agent message still uses `msg-agent-enter`.
    let role = match row.role {
        "user" => "user",
        "agent" => "agent",
        _ => "fade",
    };
    Some(crate::motion::row_enter(role))
}

/// One home row (`MessageStream` + `MessageBubble`): local-day divider, then
/// The role's flat layout — no avatars, no bubble names, 24pt group spacing.
fn home_row<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    i: usize,
    meta: &HomeRows,
    max_w: f32,
) -> El {
    let t = s.thread(which);
    let r = &t.rows[i];
    let mut root = col()
        .key(r.key.clone())
        .w_full()
        // A row leaving the window or a refreshed history unmounts at once,
        // like the reference UI. The entrance belongs to the message group below, so the
        // day divider stays put and the row never leaves a fading ghost.
        .transition(rune::Transition::none());
    if r.event == "aborted" {
        // The red error row is the one abort notice; the persisted divider
        // and the stopped badge are duplicates kept for old history only.
        return root;
    }
    if r.role == "user" {
        root = root.arrives_whole();
    } else if r.is_streaming {
        root = root.streaming(true);
    }
    if r.show_trace && !r.is_streaming {
        // `.trace-collapsible` collapses its grid row over 280 ms. A
        // completed trace row is a growth-stack row, so `fold_glide` gives
        // The row the same disclosure curve while the body fades.
        root = root.fold_glide(crate::motion::TRACE_FOLD);
    }
    if let Some(label) = &meta.dividers[i] {
        root = root.child(home_divider(label));
    }
    if !meta.visible[i] {
        return root;
    }
    let live = t.live && i + 1 == t.rows.len() && r.role != "user" && r.role != "error";
    let retry_prompt = meta.retry_prompts[i].clone();
    // The day divider stays put; the entrance belongs to the message group.
    let entrance = row_entrance(r, &t.seen_rows);
    let mut group = if !r.event.is_empty() {
        home_session_event::<S>(s, r, which, &retry_prompt)
    } else {
        match r.role {
            "user" => home_user_row::<S>(s, which, r, max_w),
            "error" => home_error_row::<S>(s, which, r, &retry_prompt),
            "system" => home_system_row(r),
            _ => home_agent_row::<S>(s, which, r, live, &retry_prompt),
        }
    };
    if let Some(entrance) = entrance {
        // Seen bookkeeping runs once for the whole visible range on the list.
        group = group.transition(entrance);
    }
    let rect = s.thread(which).scroll_place.row(&r.key);
    root.child(group).drawn_rect_into(&rect)
}

/// One-line preview for the rail card: collapse whitespace and clip.
fn user_preview(body: &str) -> String {
    let flat: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= 180 {
        return flat;
    }
    let cut: String = flat.chars().take(177).collect();
    format!("{cut}â€¦")
}

/// `ConversationRail`: one tick per user message at the scroll area's left
/// edge. Hovering a tick widens it (and eases its neighbours), then shows a
/// small preview card with that message; the rail stays out of the way at
/// rest. Up to twelve newest messages stay direct; older ones fold into one
/// quiet dash.
fn conversation_rail<S: TranscriptHost + 'static>(
    s: &RuneTranscriptState,
    which: Thread,
) -> Option<El> {
    let mut marks: Vec<usize> = Vec::new();
    for (index, row) in s.rows.iter().enumerate() {
        if row.role == "user" && !raw_of(row).trim().is_empty() {
            marks.push(index);
        }
    }
    if marks.is_empty() {
        return None;
    }
    // Six ticks at most: the rail stays a glance, not a second scrollbar.
    let start = marks.len().saturating_sub(6);
    let marks = &marks[start..];

    let mut rail = col()
        .key("conversation-rail")
        .w(24.0)
        .pin(Some(4.0), Some(16.0), None, Some(16.0))
        .justify_center()
        .gap(2.0);

    for (slot, row_index) in marks.iter().enumerate() {
        let msg = &s.rows[*row_index];
        let hovered = s.rail_hover == Some(slot);
        let near = s.rail_hover.is_some_and(|h| h.abs_diff(slot) == 1);
        // Hovered tick grows most; its direct neighbours grow a little.
        let width = if hovered {
            15.0
        } else if near {
            10.0
        } else {
            7.0
        };
        let alpha = if hovered {
            0.92
        } else if near {
            0.55
        } else {
            0.28
        };
        // Canonical user rows key `u-{id}` (the rail only rides canonical
        // viewports now; the legacy stack is empty-state only).
        let jump_key = format!("u-{}", msg.key);
        let mut tick = row()
            .key(format!("conversation-mark-{slot}"))
            .w(24.0)
            .h(14.0)
            .items_center()
            .role("button")
            .focusable(true)
            .label("Jump to this message")
            .on_press(move |_s: &mut S, tx: &mut rune::Tx| {
                tx.scroll_into_view(jump_key.clone());
            })
            .on_hover_change(move |s: &mut S, inside, _tx| {
                let thread = s.thread_mut(which);
                if inside {
                    thread.rail_hover = Some(slot);
                } else if thread.rail_hover == Some(slot) {
                    thread.rail_hover = None;
                }
            })
            .child(
                rune::el()
                    .size(width, 2.0)
                    .radius(1.0)
                    .fill(home_rgba(255.0, 255.0, 255.0, alpha)),
            );
        if hovered {
            let preview = user_preview(&msg.body);
            let stamp = clock(&msg.at);
            tick = tick.child(
                col()
                    .key("conversation-preview")
                    .absolute(26.0, -8.0)
                    .w(252.0)
                    .gap(4.0)
                    .px(11.0)
                    .py(9.0)
                    .radius(10.0)
                    .fill(home_ink("#16161a"))
                    .border(1.0, home_rgba(255.0, 255.0, 255.0, 0.12))
                    .border_layout()
                    .box_shadow(rune::Shadow {
                        x: 0.0,
                        y: 10.0,
                        blur: 28.0,
                        spread: -6.0,
                        color: home_rgba(0.0, 0.0, 0.0, 0.6),
                        inset: false,
                    })
                    .inert()
                    .child(
                        row()
                            .w_full()
                            .items_center()
                            .gap(6.0)
                            .child(
                                text("You".to_string())
                                    .font(rune::tok::TextStyle::new(10.0, 650.0))
                                    .color(home_ink("#e4e4e7")),
                            )
                            .child(rune::el().grow(1.0))
                            .child(
                                text(stamp)
                                    .font(rune::tok::TextStyle::new(9.0, 400.0))
                                    .color(home_ink("#52525b")),
                            ),
                    )
                    .child(
                        text(preview)
                            .w_full()
                            .wrap()
                            .font(rune::tok::TextStyle::new(11.0, 400.0))
                            .color(home_ink("#a1a1aa")),
                    ),
            );
        }
        rail = rail.child(tick);
    }
    Some(rail)
}

/// Home chat card body (`HouseChat` `variant="home"`): no header row — the
/// card is the floating conversation panel, just messages + prompt dock.
pub fn home_transcript_body<
    S: TranscriptHost
        + crate::settings::SettingsHost
        + session_view::TimelineHost
        + session_view::dock::DockHost
        + opencode_feature_timeline_extras::TodosHost
        + 'static,
>(
    host: &S,
    which: Thread,
    card_w: f32,
    window_h: f32,
    minimized: bool,
) -> El {
    // The reference UI caps the user bubble at 85% of the message column: card width
    // minus its 8pt side gutters, hairlines, and the scroll area's pl-8/pr-4.
    let max_w = ((card_w - 18.0 - 48.0) * 0.85).max(120.0);
    transcript_body_with::<S>(host, which, false, true, false, max_w, window_h, minimized)
}

/// Lucide `ArrowLeft` (15pt) for the drill back button.
fn drill_back_icon(size: f32, color: rune::Color) -> rune::Shape {
    let p = rune::Path::new()
        .move_to([19.0, 12.0])
        .line_to([5.0, 12.0])
        .move_to([12.0, 19.0])
        .line_to([5.0, 12.0])
        .line_to([12.0, 5.0]);
    rune::Shape::new()
        .stroke_path(&p, crate::lucide_stroke(size), rune::LineCap::Round, color)
        .view_box(24.0, 24.0)
}

/// Compact prompt dock for the docked child session. It reuses the child
/// thread's draft/live state (so sends stream into the panel) with its own
/// keys, since the main composer is mounted at the same time.
fn subagent_composer<S: TranscriptHost + 'static>(s: &RuneTranscriptState, chat: Thread) -> El {
    let t = s.thread(chat);
    let running = t.live;
    let has_text = !t.edit.text.trim().is_empty();
    let send_label = if running && !has_text {
        "Stop"
    } else {
        "Send to subagent"
    };
    let glyph = if running && !has_text {
        crate::icons::lucide(&["M6 6h12v12H6z"], 12.0, 2.0, home_ink("#0a0a0a"))
    } else {
        crate::icons::lucide(
            &["M12 19V5", "m5 12 7-7 7 7"],
            13.0,
            2.0,
            home_ink("#0a0a0a"),
        )
    };
    col().key("subagent-composer").w_full().child(
        row()
            .key("subagent-composer-wrap")
            .w_full()
            .items_end()
            .gap(6.0)
            .px(9.0)
            .py(7.0)
            .radius(12.0)
            .fill(home_ink("#111114"))
            .border(1.0, home_rgba(255.0, 255.0, 255.0, 0.12))
            .border_layout()
            .child(
                rune::text_input(&t.edit, rune::tok::TextStyle::new(12.5, 400.0))
                    .key("subagent-composer-input")
                    .grow(1.0)
                    .min_w(0.0)
                    .single_line()
                    .px(4.0)
                    .py(4.0)
                    .placeholder("Message this subagent…", home_ink("#5e626b"))
                    .caret(home_ink("#f2f2f4"), crate::motion::TEXT_SELECTION)
                    .on_edit(move |s: &mut S| &mut s.thread_mut(chat).edit)
                    .on_submit(move |s: &mut S, _tx: &mut rune::Tx| {
                        stage_send(s.thread_mut(chat));
                    }),
            )
            .child(
                rune::el()
                    .key("subagent-composer-send")
                    .role("button")
                    .focusable(true)
                    .label(send_label)
                    .size(28.0, 28.0)
                    .radius(14.0)
                    .center()
                    .fill(home_ink(if running && !has_text {
                        "#e4e4e7"
                    } else if has_text || running {
                        "#f4f4f5"
                    } else {
                        "#2b2b32"
                    }))
                    .hover(home_ink("#ffffff"))
                    .on_press(move |s: &mut S| {
                        let thread = s.thread_mut(chat);
                        if thread.live && thread.edit.text.trim().is_empty() {
                            stage_abort(thread);
                        } else {
                            stage_send(thread);
                        }
                    })
                    .child(rune::el().size(13.0, 13.0).inert().shape(glyph)),
            ),
    )
}

/// A quiet status strip above a subagent's composer, like upstream's
/// `subagent-bar`: run state, elapsed time, agent and the way back. The
/// header still owns the breadcrumb and close button; this fills the slot a
/// heavy "Session aborted" divider used to dominate.
fn subagent_status_line<S: TranscriptHost + 'static>(
    s: &RuneTranscriptState,
    drill: &SubagentDrill,
    chat: Option<Thread>,
    which: Thread,
) -> El {
    let child_rows: &[RowData] = chat
        .map(|chat| s.thread(chat).rows.as_slice())
        .filter(|rows| !rows.is_empty())
        .unwrap_or(&drill.rows);
    // opencode-rune `running_subagents`: live while child session or anything
    // below it runs. Stark maps that to drill.child_running (agent store +
    // active run) plus live child thread. Never derive from row count alone —
    // that flashed Completed on a 1-message fetch while the agent still ran.
    let running =
        drill.loading || drill.child_running || chat.is_some_and(|chat| s.thread(chat).live);
    let status = if drill.loading {
        "Opening"
    } else if drill.error.is_some() {
        "Unavailable"
    } else if running {
        "Running"
    } else if child_rows.iter().any(|row| row.stopped) {
        "Interrupted"
    } else if drill.child_status == "failed" {
        "Failed"
    } else if child_rows.is_empty() {
        "No transcript"
    } else {
        "Completed"
    };
    let color = match status {
        "Running" | "Opening" => home_ink("#e4e4e7"),
        "Unavailable" => home_ink("#fca5a5"),
        "Interrupted" => home_ink("#e4c46a"),
        "Completed" => home_ink("#86efac"),
        _ => home_ink("#8d8d96"),
    };
    let mark = match status {
        "Opening" | "Running" => rune::el()
            .key("subagent-status-dot")
            .size(6.0, 6.0)
            .radius(3.0)
            .fill(color)
            .looping(rune::LoopSpec::opacity(1.6, 0.0, 0.55, 1.0)),
        "Unavailable" => rune::el()
            .size(11.0, 11.0)
            .inert()
            .shape(crate::lucide_x(11.0, 2.0, color)),
        "Interrupted" => rune::el()
            .size(11.0, 11.0)
            .center()
            .inert()
            .child(crate::lucide_square_filled(11.0, color)),
        "Completed" => rune::el()
            .size(11.0, 11.0)
            .inert()
            .shape(crate::lucide_check(11.0, 2.0, color)),
        _ => rune::el()
            .key("subagent-status-dot")
            .size(6.0, 6.0)
            .radius(3.0)
            .fill(color),
    };
    let duration = child_rows.iter().rev().find_map(|row| {
        (!row.duration.is_empty() && row.duration != "active").then(|| row.duration.clone())
    });
    let elapsed = if running {
        live_elapsed(drill.started_ms)
    } else {
        duration.unwrap_or_else(|| live_elapsed(drill.started_ms))
    };
    let agent = child_rows
        .iter()
        .rev()
        .find_map(|row| (!row.agent_name.trim().is_empty()).then(|| row.agent_name.clone()))
        .or_else(|| (!drill.label.trim().is_empty()).then(|| drill.label.clone()))
        .unwrap_or_else(|| "Subagent".to_string());
    let mut bar = row()
        .key("subagent-status-bar")
        .w_full()
        .h(28.0)
        .items_center()
        .gap(7.0)
        .px(2.0)
        .pb(5.0)
        .child(mark)
        .child(
            text(status.to_string())
                .font(rune::tok::TextStyle::new(11.5, 500.0))
                .color(color),
        );
    if !elapsed.is_empty() {
        bar = bar
            .child(
                text("·".to_string())
                    .font(rune::tok::TextStyle::new(11.0, 400.0))
                    .color(home_ink("#5f5f68")),
            )
            .child(
                text(elapsed)
                    .font({
                        let mut style = rune::tok::TextStyle::new(10.5, 400.0).mono();
                        style.line_height = 14.0;
                        style
                    })
                    .color(home_ink("#8d8d96")),
            );
    }
    let model = chat
        .map(|chat| s.thread(chat).model.clone())
        .filter(|model| !model.trim().is_empty() && model != "Automatic Fallback");
    let who = match model {
        Some(model) => format!("{agent} · {model}"),
        None => agent,
    };
    bar.child(rune::spacer())
        .child(
            text(who)
                .max_w(170.0)
                .truncate()
                .shrink()
                .min_w(0.0)
                .font(rune::tok::TextStyle::new(11.0, 400.0))
                .color(home_ink("#8d8d96")),
        )
        .child(
            text("Main session".to_string())
                .key("subagent-status-back")
                .role("button")
                .focusable(true)
                .label("Back to main session")
                .font(rune::tok::TextStyle::new(10.5, 500.0))
                .color(home_ink("#b9bcc4"))
                .px(5.0)
                .py(3.0)
                .radius(5.0)
                .hover(home_rgba(255.0, 255.0, 255.0, 0.08))
                .on_press(move |s: &mut S| close_subagent(s.thread_mut(which))),
        )
}

/// "12s", "1m 05s", "1h 02m" from the drill's open time.
fn live_elapsed(started_ms: u64) -> String {
    if started_ms == 0 {
        return String::new();
    }
    let seconds = crate::clock::now_millis()
        .saturating_sub(started_ms)
        .saturating_div(1000);
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h {:02}m", seconds / 3600, seconds % 3600 / 60),
    }
}

/// Rows shown in a drill: the live child card thread wins (it streams and
/// accepts sends), falling back to the fetched child history.
fn drill_rows<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    chat: Option<Thread>,
) -> Option<&[RowData]> {
    if let Some(chat) = chat {
        let rows = &s.thread(chat).rows;
        if !rows.is_empty() {
            return Some(rows);
        }
    }
    s.thread(which)
        .active_subagent
        .as_ref()
        .map(|drill| drill.rows.as_slice())
}

/// Session-keyed drill view (`SubagentSessionView`): header with back +
/// breadcrumb + running status, body with the child history, read-only dock
/// notice. Stark visuals (same bubbles as the parent); Rune builds it like
/// `collapsible`/`dialog` conditional content — open state mounts the layer,
/// no height animation.
fn subagent_drill_view<
    S: TranscriptHost + crate::settings::SettingsHost + session_view::TimelineHost + 'static,
>(
    host: &S,
    s: &RuneTranscriptState,
    which: Thread,
    chat: Option<Thread>,
    _max_w: f32,
    panel: bool,
) -> El {
    let Some(drill) = s.active_subagent.as_ref() else {
        return col().key("subagent-view-empty");
    };
    let parent_title = drill.parent_title.clone();
    let child_label = if drill.label.is_empty() {
        "Subagent".to_string()
    } else {
        drill.label.clone()
    };
    let retry_child = drill.child_id.clone();
    let retry_label = drill.label.clone();
    let retry_ws = drill.workspace_id.clone();
    let loading = drill.loading;
    let source_rows: &[RowData] = drill_rows::<S>(host, which, chat).unwrap_or(&[]);
    let row_count = source_rows.len();
    let has_error = drill.error.is_some();
    // Header (`.subagent-session-view-header`): 52pt, 14px sides, hairline.
    let mut header = row()
        .key("subagent-view-header")
        .w_full()
        .min_h(52.0)
        .items_center()
        .gap(9.0)
        .px(14.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], home_rgba(255.0, 255.0, 255.0, 0.075))
        .border_layout()
        .fill(home_ink("#0b0b0b"));
    if !panel {
        header = header.child(
            rune::el()
                .key("subagent-view-back")
                .role("button")
                .focusable(true)
                .label("Back to main session")
                .size(30.0, 30.0)
                .radius(8.0)
                .center()
                .hover(home_rgba(255.0, 255.0, 255.0, 0.07))
                .on_press(move |s: &mut S| close_subagent(s.thread_mut(which)))
                .child(
                    rune::el()
                        .size(15.0, 15.0)
                        .inert()
                        .shape(drill_back_icon(15.0, home_ink("#8e9098"))),
                ),
        );
    }
    header = header.child(
        row()
            .key("subagent-view-crumb")
            .grow(1.0)
            .min_w(0.0)
            .items_center()
            .gap(7.0)
            .child(
                text(parent_title)
                    .key("subagent-view-parent")
                    .role("button")
                    .focusable(true)
                    .label("Back to main session")
                    .font(rune::tok::TextStyle::new(12.0, 400.0))
                    .color(home_ink("#777982"))
                    .truncate()
                    .max_w(132.0)
                    .on_press(move |s: &mut S| close_subagent(s.thread_mut(which))),
            )
            .child(
                text("/".to_string())
                    .font(rune::tok::TextStyle::new(12.0, 400.0))
                    .color(home_ink("#62646d")),
            )
            .child(
                text(child_label)
                    .key("subagent-view-child")
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate()
                    .font(rune::tok::TextStyle::new(12.5, 600.0))
                    .color(home_ink("#e1e1e5")),
            ),
    );
    if panel {
        header = header.child(
            rune::el()
                .key("subagent-panel-close")
                .role("button")
                .focusable(true)
                .label("Close subagent panel")
                .size(26.0, 26.0)
                .radius(7.0)
                .center()
                .hover(home_rgba(255.0, 255.0, 255.0, 0.08))
                .on_press(move |s: &mut S| close_subagent(s.thread_mut(which)))
                .child(rune::el().size(14.0, 14.0).inert().shape(crate::lucide_x(
                    14.0,
                    2.0,
                    home_ink("#8e9098"),
                ))),
        );
    }
    if loading {
        header = header.child(
            row()
                .key("subagent-view-status")
                .items_center()
                .gap(5.0)
                .child(
                    rune::el()
                        .size(6.0, 6.0)
                        .radius(3.0)
                        .fill(home_ink("#fafafa"))
                        .looping(rune::LoopSpec::opacity(1.6, 0.0, 0.55, 1.0)),
                )
                .child(
                    text("running".to_string())
                        .font(rune::tok::TextStyle::new(10.0, 400.0))
                        .color(home_ink("#858790")),
                ),
        );
    }
    // Body (`.subagent-session-view-body`): loading / error / empty / rows.
    // Rows reuse the parent's bubbles via host closures (same builders, same
    // Stark visuals); the drill mounts them with `virtual_rows` so handlers
    // resolve through the host like the main body. Conditional content only,
    // no height animation (Rune `collapsible` rule).
    let body: El = if loading && row_count == 0 {
        col()
            .key("subagent-view-loading")
            .w_full()
            .grow(1.0)
            .min_h(180.0)
            .center()
            .gap(9.0)
            .child(
                rune::el()
                    .size(18.0, 18.0)
                    .inert()
                    .shape({
                        const K: f32 = 4.971;
                        let p = rune::Path::new()
                            .move_to([12.0, 3.0])
                            .cubic_to([12.0 + K, 3.0], [21.0, 12.0 - K], [21.0, 12.0])
                            .cubic_to([21.0, 12.0 + K], [12.0 + K, 21.0], [12.0, 21.0])
                            .cubic_to([12.0 - K, 21.0], [3.0, 12.0 + K], [3.0, 12.0]);
                        rune::Shape::new()
                            .stroke_path(
                                &p,
                                crate::lucide_stroke(18.0),
                                rune::LineCap::Round,
                                home_ink("#8e9098"),
                            )
                            .view_box(24.0, 24.0)
                    })
                    .looping(rune::LoopSpec::rotation(1.0)),
            )
            .child(
                text("Opening child chat…".to_string())
                    .font(rune::tok::TextStyle::new(12.0, 400.0))
                    .color(home_ink("#70727b")),
            )
    } else if has_error {
        col()
            .key("subagent-view-error")
            .w_full()
            .grow(1.0)
            .min_h(180.0)
            .center()
            .gap(9.0)
            .child(
                text("That child chat is no longer available.".to_string())
                    .font(rune::tok::TextStyle::new(12.0, 400.0))
                    .color(home_ink("#70727b")),
            )
            .child(
                text("Try again".to_string())
                    .key("subagent-view-retry")
                    .role("button")
                    .focusable(true)
                    .label("Retry opening child chat")
                    .font(rune::tok::TextStyle::new(11.5, 400.0))
                    .color(home_ink("#c7c8ce"))
                    .on_press(move |s: &mut S| {
                        let t = s.thread_mut(which);
                        // Re-open drops the error and restarts the fetch.
                        t.active_subagent = None;
                        t.drill_inbox = None;
                        t.drill_key = None;
                        open_subagent(t, &retry_child, &retry_label, Some(&retry_ws));
                    }),
            )
    } else if row_count == 0 {
        col()
            .key("subagent-view-empty-rows")
            .w_full()
            .grow(1.0)
            .min_h(180.0)
            .center()
            .child(
                text("No transcript recorded yet.".to_string())
                    .font(rune::tok::TextStyle::new(12.0, 400.0))
                    .color(home_ink("#70727b")),
            )
    } else {
        // Canonical child transcript: the same upstream timeline as the
        // main surface, fed by the synthetic drill thread synced from
        // these rows (see `sync_drill_canonical`).
        let pal = session_view::palette::pal(true);
        let transcript = s.sync_drill_canonical(
            source_rows,
            &drill.child_id,
            &drill.workspace_id,
            &s.model,
            drill.child_running,
        );
        col()
            .key("subagent-view-rows")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(session_view::timeline_area(
                host,
                &pal,
                &drill.child_id,
                Some(&transcript),
                Vec::new(),
                None,
            ))
    };
    // Child prompt dock: the same composer as the main chat, bound to the
    // child's card thread so sends stream into this panel.
    let dock = match chat {
        Some(chat) => col()
            .key("subagent-view-dock")
            .w_full()
            .border_sides([0.0, 1.0, 0.0, 0.0], home_rgba(255.0, 255.0, 255.0, 0.07))
            .border_layout()
            .fill(home_ink("#0b0b0b"))
            .px(12.0)
            .pt(8.0)
            .pb(10.0)
            .child(subagent_status_line::<S>(s, drill, Some(chat), which))
            .child(subagent_composer::<S>(s, chat)),
        None => col()
            .key("subagent-view-dock")
            .w_full()
            .border_sides([0.0, 1.0, 0.0, 0.0], home_rgba(255.0, 255.0, 255.0, 0.07))
            .border_layout()
            .fill(home_ink("#0b0b0b"))
            .px(12.0)
            .pt(8.0)
            .pb(10.0)
            .child(subagent_status_line::<S>(s, drill, None, which))
            .child(
                text("This child session cannot be messaged from here.".to_string())
                    .key("subagent-view-nodock")
                    .px(4.0)
                    .py(6.0)
                    .font(rune::tok::TextStyle::new(11.0, 400.0))
                    .color(home_ink("#777982")),
            ),
    };
    col()
        .key(if panel {
            "subagent-panel-surface"
        } else {
            "subagent-view"
        })
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .fill(home_ink("#0b0b0b"))
        .child(header)
        .child(
            // Canonical rows carry their own scroll viewport; the legacy
            // loading/error/empty states keep Stark's stick-bottom wrapper.
            if !(loading && row_count == 0) && !has_error && row_count > 0 {
                body
            } else {
                col()
                    .key("subagent-view-body")
                    .w_full()
                    .grow(1.0)
                    .min_h(0.0)
                    .scroll(ScrollSpec { stick_bottom: true })
                    .child(body)
            },
        )
        .child(dock)
}

/// Right-hand subagent session panel (`SubagentSessionView` docked like the
/// reference split view): the main chat stays visible and the child session
/// slides in beside it. Desktop only; phones keep the full-width drill.
pub fn subagent_panel<
    S: TranscriptHost + crate::settings::SettingsHost + session_view::TimelineHost + 'static,
>(
    host: &S,
    s: &RuneTranscriptState,
    which: Thread,
    chat: Option<Thread>,
    width: f32,
) -> Option<El> {
    s.active_subagent.as_ref()?;
    let inner_w = (width - 32.0).max(200.0);
    Some(
        col()
            .key("subagent-panel")
            .w(width)
            .h_full()
            .min_h(0.0)
            .fill(home_ink("#0b0b0b"))
            .border_sides([1.0, 0.0, 0.0, 0.0], home_rgba(255.0, 255.0, 255.0, 0.10))
            .border_layout()
            .child(subagent_drill_view::<S>(
                host,
                s,
                which,
                chat,
                inner_w * 0.85,
                true,
            )),
    )
}

/// Prompt dock for one thread. Shared by the home card and the docked
/// subagent session so the child gets the same composer (send/stop, provider,
/// usage, attachments) as the main chat.
fn thread_composer<S: TranscriptHost + crate::settings::SettingsHost + 'static>(
    s: &RuneTranscriptState,
    which: Thread,
    dock_compact: bool,
) -> El {
    let t = s.thread(which);
    super::composer::composer_card(
        &t.edit,
        std::rc::Rc::new(move |s: &mut S| &mut s.thread_mut(which).edit),
        t.voice.meter(),
        t.live,
        super::composer::ComposerMeta {
            target: &t.run_target,
            usage: &t.usage,
            usage_open: t.usage_open,
            provider_label: &t.provider.label,
            provider_warn: t.provider.warn,
            model: &t.model,
            // HouseChat's PromptDock never passes `onModelChange`, so the
            // home card has no model dropup (the reference UI renders provider only).
            models: if dock_compact { &[] } else { &t.models },
            model_open: t.model_open,
            attachments: &t.draft_attachments,
            attachments_error: t.attachments_error.as_deref(),
            attachments_dragging: t.attachments_dragging,
            workspace_id: &t.workspace_id,
            chat_id: &t.chat_id,
            hover: &t.hover,
        },
        super::composer::ComposerButtons {
            voice: std::rc::Rc::new(move |s: &mut S| {
                // The dock only arms live mode (warms models, shows the
                // island idle). Capture starts from the island's mic, or
                // from Ctrl+Space while armed — never here. Web has no
                // island, so its dock keeps the direct capture toggle.
                #[cfg(target_arch = "wasm32")]
                {
                    let bus = &mut s.thread_mut(which).voice;
                    if bus.live {
                        bus.stop_capture();
                    } else {
                        bus.start_capture();
                    }
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let bus = &mut s.thread_mut(which).voice;
                    bus.set_armed(!bus.armed && !bus.live);
                }
            }),
            cancel: std::rc::Rc::new(move |s: &mut S| stage_abort(s.thread_mut(which))),
            local: std::rc::Rc::new(move |s: &mut S| {
                s.thread_mut(which).run_target = "local".to_string();
            }),
            cloud: std::rc::Rc::new(move |s: &mut S| {
                s.thread_mut(which).run_target = "cloud".to_string();
            }),
            usage: std::rc::Rc::new(move |s: &mut S| {
                let open = s.thread_mut(which).usage_open;
                s.thread_mut(which).usage_open = !open;
            }),
            send: std::rc::Rc::new(move |s: &mut S| {
                stage_send(s.thread_mut(which));
            }),
            model_menu: std::rc::Rc::new(move |s: &mut S| {
                let open = s.thread_mut(which).model_open;
                s.thread_mut(which).model_open = !open;
            }),
            model_pick: std::rc::Rc::new(move |s: &mut S, id: String| {
                s.thread_mut(which).model = id;
                s.thread_mut(which).model_open = false;
            }),
            stats: std::rc::Rc::new(move |s: &mut S| {
                s.thread_mut(which).stats_open = true;
                s.thread_mut(which).usage_open = false;
            }),
            config: std::rc::Rc::new(move |s: &mut S| {
                let (host, port) = {
                    let thread = s.thread(which);
                    (thread.api_host.clone(), thread.api_port)
                };
                let thread = s.thread_mut(which);
                thread.agent_config.open = false;
                crate::provider_keys::open_provider_keys(&mut thread.provider_keys, host, port);
            }),
            attach: std::rc::Rc::new(move |s: &mut S, tx: &mut rune::Tx| {
                open_attachment_picker(s, which, tx);
            }),
            remove_attachment: std::rc::Rc::new(move |s: &mut S, target: String| {
                remove_draft_attachment(s.thread_mut(which), &target);
            }),
            drop_files: std::rc::Rc::new(move |s: &mut S, files: &[std::path::PathBuf]| {
                drop_attachment_files(s.thread_mut(which), files);
            }),
            drop_hover: std::rc::Rc::new(move |s: &mut S, over: bool| {
                s.thread_mut(which).attachments_dragging = over;
            }),
        },
    )
}

/// The canonical OpenCode timeline viewport for one thread
/// (`docs/ui-parity-ledger.md`): upstream `session-view` rendering the
/// bridged transcript, inside Stark's viewport column. Modal overlays
/// (image viewer, diagram lightbox, execute details) mount at the app
/// root via `session_view::overlays` where the `Cx` lives.
fn canonical_viewport<
    S: TranscriptHost + crate::settings::SettingsHost + session_view::TimelineHost + 'static,
>(
    host: &S,
    thread: &RuneTranscriptState,
) -> El {
    let session_id = if thread.chat_id.trim().is_empty() {
        "stark-thread".to_string()
    } else {
        thread.chat_id.clone()
    };
    let transcript = crate::transcript_bridge::canonical_transcript(thread);
    let pal = session_view::palette::pal(true);
    col()
        .key("transcript-viewport")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        // Publish the drawn rect like the legacy viewport did: Stark's
        // content-width host reads and scroll-place capture depend on it.
        .drawn_rect_into(&thread.scroll_place.viewport)
        .child(session_view::timeline_area(
            host,
            &pal,
            &session_id,
            Some(&transcript),
            Vec::new(),
            None,
        ))
}

// Layout flags stay explicit: head, dock, sheets, home width, window height, fold.
#[allow(clippy::too_many_arguments)]
fn transcript_body_with<
    S: TranscriptHost
        + crate::settings::SettingsHost
        + session_view::TimelineHost
        + session_view::dock::DockHost
        + opencode_feature_timeline_extras::TodosHost
        + 'static,
>(
    host: &S,
    which: Thread,
    show_head: bool,
    dock_compact: bool,
    show_sheets: bool,
    home_max_w: f32,
    window_h: f32,
    folded: bool,
) -> El {
    let s = host.thread(which);
    #[cfg(test)]
    TRANSCRIPT_VIEW_BUILDS.with(|count| count.set(count.get() + 1));
    // Index-built rows: layout builds only the mounted window (viewport + up to
    // two viewports either side), so a 10k transcript commits in window time.
    // Handlers must find items by key, never by index (see `RowSource` docs).
    // Thread padding lives on the stack (outside rows, estimates stay valid);
    // user rows `justify_end` with content-sized bubbles like
    // `.canvas-bubble-row.is-user`; agent bubbles `grow` full width.
    let home = !show_head;
    // The reference UI's home scroll area is `pl-8 pr-4 py-3`; the sheet keeps 12pt.
    // One selection group around the virtual list: a drag crosses messages,
    // and Rune pins offscreen rows so the selection survives the window.
    let mut stack = col()
        .key("transcript-stack")
        .growth(GrowthSpec::default())
        .selection_group(true);
    stack = if home {
        stack.pl(32.0).pr(16.0).pt(12.0).pb(12.0)
    } else {
        stack.px(12.0)
    };
    let home_rows = if home {
        Some(HomeRows::new(&s.rows))
    } else {
        None
    };
    // Empty home thread (`MessageStream` isEmpty): a 60vh drop surface with
    // The centered "What to do Boss?" prompt. It lives inside the scroll
    // area, so the card caps at 74vh and the prompt sits at the bottom
    // (stick-to-bottom), exactly like the reference UI. A live voice bubble counts as
    // content: speaking into an empty chat shows the interim bubble, not the
    // empty surface (the reference UI's `voice-live-input` is a real message).
    let voice_extra = usize::from(home && s.voice.live && !s.voice.live_text.trim().is_empty());
    let row_total = s.rows.len() + voice_extra;
    let stack = if home && s.rows.is_empty() && voice_extra == 0 {
        stack.child(
            col()
                .key("transcript-empty")
                .w_full()
                .h((window_h * 0.6).max(80.0))
                .center()
                .child(
                    text("What to do Boss?".to_string())
                        .font({
                            let mut style = rune::tok::TextStyle::new(19.0, 500.0);
                            // `tracking-tight`: -0.025em.
                            style.tracking = -0.475;
                            style
                        })
                        .color(home_ink("#ffffff")),
                ),
        )
    } else {
        stack
            .virtual_rows(
                s.rows.len() + voice_extra,
                ESTIMATED_ROW_H,
                // Typed to the window state `S` (Rune checks the registration):
                // read rows through the host, never by closing over `s`.
                move |s: &S, i| {
                    if i < s.thread(which).rows.len() {
                        Cow::Borrowed(s.thread(which).rows[i].key.as_str())
                    } else {
                        // The reference UI's stable `voice-live-input` id for the interim
                        // bubble (overwritten in place per `transcript` event).
                        Cow::Owned("voice-live-input".to_string())
                    }
                },
                move |s: &S, i| {
                    let t = s.thread(which);
                    if i >= t.rows.len() {
                        // Trailing interim dictation bubble (no meta entry, no
                        // actions — like the reference UI's plain live bubble).
                        return voice_live_bubble::<S>(s, which, &t.voice.live_text, home_max_w);
                    }
                    if let Some(meta) = &home_rows {
                        return home_row::<S>(s, which, i, meta, home_max_w);
                    }
                    // Live row: the streaming agent row (last, non-user, non-error)
                    // while a run is in flight. Mirrors
                    // `.canvas-bubble-row.is-live .canvas-bubble` (`#1b1b20`, .10
                    // hairline) plus the 3-dot `.canvas-bubble-typing` bounce
                    // (1.1s period, .14s stagger).
                    let live_row = t.live
                        && i + 1 == t.rows.len()
                        && t.rows[i].role != "user"
                        && t.rows[i].role != "error";
                    let r = &s.thread(which).rows[i];
                    // Role palette from `canvas.css` `.canvas-bubble*`: per-role
                    // fills, hairlines (agent .05 / user .075 / live .10), and
                    // The translucent rose error system; 22px avatars, 11px/650
                    // `#f0f0f3` name headers, role-tinted 12.5px bodies
                    // (`#dedee5` user, `#d2d2da` agent).
                    let (fill, hair_a, avatar_bg, initial, initial_ink, name, body_ink) =
                        match r.role {
                            "user" => (
                                "#28282f", 0.075, "#303038", "Y", "#e6e6ec", "You", "#dedee5",
                            ),
                            "error" => (
                                "#fb718511",
                                0.24,
                                "#3a2226",
                                "!",
                                "#f0f0f3",
                                "Error",
                                "#d2d2da",
                            ),
                            "system" => (
                                "#101013", 0.05, "#24242a", "S", "#c9c9d1", "System", "#d2d2da",
                            ),
                            _ => (
                                "#19191e", 0.05, "#24242a", "A", "#c9c9d1", "Agent", "#d2d2da",
                            ),
                        };
                    let ink =
                        |hex: &'static str| rune::color::hex(hex).unwrap_or(rune::Color::BLACK);
                    let hairline = if live_row {
                        rune::Color {
                            r: 1.0,
                            g: 1.0,
                            b: 1.0,
                            a: 0.10,
                        }
                    } else if r.role == "error" {
                        rune::color::hex("#fb71853d").unwrap_or(rune::Color::BLACK)
                    } else {
                        rune::Color {
                            r: 1.0,
                            g: 1.0,
                            b: 1.0,
                            a: hair_a,
                        }
                    };
                    let name_style = rune::tok::TextStyle::new(11.0, 650.0);
                    let initial_style = rune::tok::TextStyle::new(9.5, 700.0);
                    let bubble = col()
                        .key(format!("{}-bubble", r.key))
                        .radius(14.0)
                        .fill(ink(if live_row { "#1b1b20" } else { fill }))
                        .border(1.0, hairline)
                        .px(13.0)
                        .py(10.0)
                        .child(
                            text(name.to_string())
                                .key(format!("{}-name", r.key))
                                .font(name_style)
                                .color(ink("#f0f0f3")),
                        )
                        .child(render_body::<S>(s, which, &r.key, &r.body, body_ink));
                    // Bubble foot (`canvas-bubble-foot`): `hh:MM AM/PM`, nothing
                    // else. The compact card bubble stays display-only; the
                    // full transcript owns copy/rewind, as the reference UI's card does.
                    let bubble = match clock(&r.at) {
                        t if t.is_empty() => bubble,
                        t => bubble.child(
                            text(t)
                                .key(format!("{}-time", r.key))
                                .font(rune::tok::TextStyle::new(10.0, 400.0))
                                .color(ink("#71717a")),
                        ),
                    };
                    // Typing bounce on the live row only (`.canvas-bubble-typing`).
                    let bubble = if live_row {
                        let mut dots = row()
                            .key(format!("{}-typing", r.key))
                            .items_center()
                            .gap(3.0)
                            .pt(4.0);
                        for (n, delay) in [0.0, 0.14, 0.28].into_iter().enumerate() {
                            dots = dots.child(
                                rune::el()
                                    .key(format!("{}-typing-{n}", r.key))
                                    .size(3.0, 3.0)
                                    .radius(1.5)
                                    .fill(ink("#9b9ba5"))
                                    .looping(rune::LoopSpec::opacity(1.1, delay, 0.35, 1.0)),
                            );
                        }
                        bubble.child(dots)
                    } else {
                        bubble
                    };
                    let bubble = if r.role == "user" {
                        // Content-sized (no `grow`) + `justify_end` row hugs right
                        // like `.canvas-bubble-row.is-user`. `max_w` bounds the
                        // wrap: 468 viewport − 24 stack px − 22 avatar − 8 gap.
                        // Without it the bubble measures max-content and overflows.
                        bubble.max_w(414.0)
                    } else {
                        bubble.grow(1.0).min_h(0.0)
                    };
                    let message = row()
                        .key(r.key.clone())
                        .role("bubble")
                        .label(r.role.to_string())
                        .w_full()
                        .gap(8.0)
                        .child(
                            rune::el()
                                .key(format!("{}-avatar", r.key))
                                .size(22.0, 22.0)
                                .radius(11.0)
                                .fill(ink(avatar_bg))
                                .center()
                                .child(
                                    text(initial.to_string())
                                        .font(initial_style)
                                        .color(ink(initial_ink)),
                                ),
                        )
                        .child(bubble);
                    let rect = s.thread(which).scroll_place.row(&r.key);
                    let message = if r.role == "user" {
                        message.justify_end()
                    } else {
                        message
                    };
                    message.drawn_rect_into(&rect)
                },
            )
            // Skip the per-row key calls when the key sequence cannot have
            // changed. The fingerprint catches appends, same-count
            // replacements and reorders; the chat id catches a thread swap.
            // One screen of rows plus a small overscan, like the reference
            // timeline: a single reply can be screens tall, and Rune's pinned
            // default would mount 32 of them on every tab visit.
            .virtual_overscan(0.5, 0.25)
            // Seed unmounted rows with the same per-role/content estimate the
            // pure transcript window uses, instead of one uniform 96 pt row.
            // Mounted rows replace it with their real extent after layout.
            .virtual_row_heights(move |s: &S, i| {
                let t = s.thread(which);
                let Some(row) = t.rows.get(i) else {
                    return Some(ESTIMATED_ROW_H);
                };
                let role = match row.role {
                    "user" => stark_kit::Role::User,
                    "error" => stark_kit::Role::Error,
                    "system" => stark_kit::Role::System,
                    _ => stark_kit::Role::Agent,
                };
                Some(stark_kit::transcript::estimate_row_height(
                    role,
                    row.body.len(),
                ))
            })
            .virtual_row_heights_version({
                let total_body: usize = s.rows.iter().map(|row| row.body.len()).sum();
                (row_total, row_keys_fingerprint(&s.rows), total_body)
            })
            // Assistive technology reads the mounted rows as one ordered set.
            // The live dictation bubble is the last item while it exists.
            .virtual_row_set_pos(move |i| (i < row_total).then_some((i + 1, Some(row_total))))
            .virtual_rows_version({
                let thread = match &which {
                    Thread::Main => "main",
                    Thread::Open => "open",
                    // `s.chat_id` below distinguishes one card from another.
                    Thread::Card(_) => "card",
                };
                (
                    thread,
                    s.rows.len(),
                    row_keys_fingerprint(&s.rows),
                    s.chat_id.as_str(),
                )
            })
            // One callback for the visible range, instead of one handler per row.
            // Record only, as opencode-rune's timeline does (`on_visible_rows`
            // returns false): a row that scrolls into view was built in this
            // commit with its entrance, and the set keeps a remount from
            // replaying it. Returning true here would make Rune re-run the whole
            // transcript view in the same frame on every new row, which is what
            // made long chats stutter while scrolling.
            .on_visible_rows(move |s: &mut S, range| {
                let t = s.thread_mut(which);
                t.scroll_place.shown(
                    range
                        .clone()
                        .filter_map(|i| t.rows.get(i).map(|row| row.key.as_str())),
                );
                // The bottom's own callback and the scroll offset are the
                // authority; this is the fallback for frames where the
                // visible window ends before the last row.
                if range.end < t.rows.len() {
                    t.scroll_place.at_end = false;
                    t.scroll_place.at_end_live.set(0.0);
                }
                for i in range {
                    let Some(row) = t.rows.get(i) else { continue };
                    if !t.seen_rows.contains(&row.key) {
                        t.seen_rows.insert(row.key.clone());
                    }
                }
                t.scroll_place.capture();
                false
            })
    };
    // Bounded root (window height) + growing viewport: the viewport takes the
    // free space between title and composer instead of pushing the composer
    // off-screen (an `h_full` viewport in an auto-height column does that).
    // Canonical timeline everywhere except the folded dock-only card and
    // the empty home surface (Stark-owned "What to do Boss?" empty state).
    // The legacy stack below remains built for the empty case only; the
    // canonical path ignores it (its row builders never run unmounted).
    let canonical = !folded && !(home && s.rows.is_empty() && voice_extra == 0);
    let pill = s.scroll_pill.clone();
    let end_live = s.scroll_place.at_end_live.clone();
    let viewport = if canonical {
        canonical_viewport::<S>(host, s)
    } else {
        col()
            .key("transcript-viewport")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            // While a saved place is landing, do not stick to the bottom: the
            // restore puts the row where the reader left it, and only reaching
            // the end again resumes following.
            .scroll(ScrollSpec {
                stick_bottom: !s.scroll_place.restoring,
            })
            // Known virtual-row heights: keep the reader's proportion of the
            // transcript across window and pane resizes instead of jumping to the
            // old absolute offset.
            .scroll_resize_proportion(true)
            .on_scroll_offset(move |at| {
                // The reference UI shows the pill past 120pt from the bottom; fade it in
                // over the following 40pt so it never pops.
                let distance = (at.max[1] - at.offset[1]).max(0.0);
                pill.set(((distance - 120.0) / 40.0).clamp(0.0, 1.0));
                // `on_visible_rows` uses this on the same frame: capture() copies
                // it into the place reader, so a text-only wheel that leaves the
                // end is not mistaken for following it.
                end_live.set(if distance <= 1.0 { 1.0 } else { 0.0 });
            })
            // The place reader: at the end there is no place to remember, and
            // `on_visible_rows` captures one whenever the window moves.
            .on_at_bottom_if(move |s: &mut S, at| {
                let place = &mut s.thread_mut(which).scroll_place;
                place.at_end = at;
                place.at_end_live.set(if at { 1.0 } else { 0.0 });
                if at {
                    place.restoring = false;
                }
                false
            })
            // Desktop's 20px four-stop bottom mask (`index.css:96-107`). Only
            // the bottom fades: the top meets the card edge.
            .scroll_fade(
                ScrollFade::strength(20.0)
                    .stops(&[(0.25, 0.16), (0.5, 0.5), (0.75, 0.84)])
                    .end_only(),
            )
            .drawn_rect_into(&s.scroll_place.viewport)
            .child(stack)
            // Chromium's 8pt gutter bar: a 4pt pill that shows while the pointer
            // is over the transcript. It wraps the viewport *after* its stack, so
            // the virtual rows still see the scroll ancestor Rune requires.
            .scroll_bar_styled(
                ScrollBarStyle::native(
                    home_rgba(255.0, 255.0, 255.0, 0.10),
                    home_rgba(255.0, 255.0, 255.0, 0.28),
                )
                .inside(),
            )
    };
    let mut root = col()
        .key("stark-transcript")
        .w_full()
        // `grow`, not `h_full`: fills a standalone window and shares a shell
        // column with the tab bar without overflowing it. `min_w(0)`: the
        // docked drill panel row must be able to squeeze this column.
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .hover_motion_within(crate::motion::HOVER, crate::motion::HOVER);
    // The home card supplies the surface (rgba 13,13,16/.94); the standalone
    // sheet still paints its own opaque page background.
    if show_head {
        root = root.fill(bg());
    }
    if show_head {
        root = root.child(
            row()
                .key("transcript-head")
                .w_full()
                .items_center()
                .gap(8.0)
                .px(16.0)
                .pt(14.0)
                .pb(10.0)
                .child(
                    text(s.title.clone())
                        .key("transcript-title")
                        .grow(1.0)
                        .color(rune::color::hex("#f2f2f5").unwrap_or(rune::Color::BLACK)),
                )
                // Sticky notes (chat scope, like `ChatView.tsx`'s NotesButton).
                .child(super::notes::notes_button::<S>(
                    &s.notes,
                    which,
                    s.chat_id.clone(),
                ))
                .child(
                    text("Settings".to_string())
                        .key("settings-open")
                        .role("button")
                        .focusable(true)
                        .label("Open settings")
                        .font(rune::tok::TextStyle::new(11.0, 500.0))
                        .color(rune::color::hex("#8a8a93").unwrap_or(rune::Color::BLACK))
                        .on_press(move |s: &mut S| {
                            let thread = s.thread_mut(which);
                            let (host, port) = (thread.api_host.clone(), thread.api_port);
                            thread.settings.open(host, port);
                        }),
                ),
        );
    }
    // `MessageStream` wrapper: scroll area plus the turn-mark rail pinned to
    // its left edge (the reference UI mounts the rail above the scroller).
    let mut view = col()
        .key("transcript-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(viewport);
    // Stark's conversation rail rides beside the canonical viewport too
    // (its ticks jump by canonical user-row key); only the jump lane is
    // legacy-only (canonical owns jump-to-latest inside `jump::over`).
    if let Some(rail) = conversation_rail::<S>(s, which) {
        view = view.child(rail);
    }
    // Jump-to-latest lane (opencode-rune `jump-lane`): a reserved row under
    // the viewport, above the composer, so the pill never covers the last
    // message. The lane keeps its height while the pill is hidden, so the
    // transcript does not jump when it fades in.
    if !canonical {
        view = view.child(
            row()
                .key("jump-lane")
                .w_full()
                .h(40.0)
                .items_center()
                .justify_center()
                .child(
                    row()
                        .key("scroll-bottom-pill")
                        .role("button")
                        .focusable(true)
                        .label("Jump to latest")
                        .items_center()
                        .gap(6.0)
                        .px(12.0)
                        .py(6.0)
                        .radius(999.0)
                        .border(1.0, home_rgba(255.0, 255.0, 255.0, 0.12))
                        .border_layout()
                        .fill(home_rgba(24.0, 24.0, 28.0, 0.92))
                        .shadow(
                            10.0,
                            30.0,
                            rune::Color {
                                r: 0.0,
                                g: 0.0,
                                b: 0.0,
                                a: 0.4,
                            },
                        )
                        .live_opacity(&s.scroll_pill)
                        .on_press(|_: &mut S, tx: &mut rune::Tx| {
                            tx.scroll_to_bottom("transcript-viewport");
                        })
                        .child(
                            rune::el()
                                .size(13.0, 13.0)
                                .inert()
                                .shape(home_icon_arrow_down(13.0, home_ink("#cfcfd6"))),
                        )
                        .child(
                            text("Latest".to_string())
                                .font({
                                    let mut style = rune::tok::TextStyle::new(11.5, 600.0);
                                    style.line_height = 17.25;
                                    style
                                })
                                .color(home_ink("#cfcfd6")),
                        ),
                ),
        );
    }
    if !folded {
        root = root.child(view);
    }
    // Thread-local running banner: the standalone view carries it here; the
    // shell's sheet drops it (sheet keeps its own). The folded home card hides
    // The whole message area and keeps only the prompt dock.
    if s.live && !folded {
        root = root.child(
            text("Running".to_string())
                .key("transcript-live")
                .px(16.0)
                .color(rune::color::hex("#ededf0").unwrap_or(rune::Color::BLACK)),
        );
    }
    // Canonical dock face (question > permission, upstream
    // `session_view::dock`) owns the prompt dock while a request waits:
    // the composer is not built at all while the face is up, so its draft
    // stays untouched for later. The face renders through the root host's
    // active session (ShellState: sheet thread when open, else main), so
    // only the body that IS the active session mounts it.
    let dock_pal = session_view::palette::pal(true);
    let is_active_body =
        <S as session_view::TimelineHost>::active_session_id(host) == Some(s.chat_id.as_str());
    let dock_face = if is_active_body {
        session_view::composer::request_dock(host, &dock_pal)
    } else {
        None
    };
    let face_up = dock_face.is_some();
    // Composer card: shared `.premium-surface` dock (see `composer.rs`).
    // Send (button or Enter) stages the field as a user row, marks the run
    // live, and spawns the blocking chat-run thread; frames land in
    // `inbox`, drained by the `poll` hook before every frame.
    let composer_card = if face_up {
        None
    } else {
        Some(thread_composer::<S>(s, which, dock_compact))
    };
    let dock = if dock_compact {
        // Inside the home chat card the outer card owns the 8pt gutter and
        // The reference UI nests two wrappers here: HouseChat `pt-1` then PromptDock's
        // `px-2 pt-1.5 pb-1.5` (safe-area inline override = 6pt bottom).
        // The ask slot has the same 6pt top/bottom (its inline paddingBottom
        // overrides `md:pb-2`), while the composer dock keeps the tuned 10pt
        // top the transcript math above already proved out.
        let ask_up = face_up;
        rune::el()
            .key("composer-dock")
            .w_full()
            .px(8.0)
            .pt(if ask_up { 6.0 } else { 10.0 })
            .pb(6.0)
    } else {
        rune::el()
            .key("composer-dock")
            .w_full()
            .px(16.0)
            .pt(6.0)
            .pb(14.0)
    };
    let ask_up = face_up;
    let dock_child = match dock_face {
        Some(face) => face,
        None => composer_card.expect("composer built when no dock request is pending"),
    };
    // The queue pullout attaches to the top edge of the composer, matching
    // the reference `SessionQueuePanel`. A pending question owns the dock, so
    // the queue waits until it is answered.
    let dock_stack = if ask_up {
        dock_child
    } else {
        let mut stack = col().key("composer-dock-stack").w_full();
        if let Some(panel) = super::session_history::queue_panel(s) {
            stack = stack.child(panel);
        }
        // Canonical plan pill/panel over the composer (upstream hides
        // `todowrite` calls in the timeline; this is where the plan
        // lives). Active body only, like the dock face.
        if is_active_body {
            let pal = session_view::palette::pal(true);
            if let Some(panel) =
                opencode_feature_timeline_extras::todos::panel::<S>(host, &pal, &s.chat_id)
            {
                stack = stack.child(panel);
            }
            if let Some(pill) =
                opencode_feature_timeline_extras::todos::pill::<S>(host, &pal, &s.chat_id)
            {
                stack = stack.child(row().key("todo-pill-row").w_full().child(pill));
            }
        }
        stack.child(dock_child)
    };
    root = root.child(dock.child(dock_stack));
    if show_sheets {
        if s.settings.open {
            let (w, h) = transcript_window();
            root = root.child(crate::settings::settings_sheet::<S>(&s.settings, w, h));
        }
        if s.notes.open {
            root = root.child(super::notes::notes_sheet::<S>(&s.notes, which));
        }
        if s.stats_open {
            let context_limit = s
                .models
                .iter()
                .find(|model| model.id == s.model)
                .map(|model| model.context)
                .unwrap_or(0);
            root = root.child(super::token_stats::stats_sheet::<S>(
                &s.usage,
                context_limit,
                std::rc::Rc::new(move |s: &mut S| {
                    s.thread_mut(which).stats_open = false;
                }),
            ));
        }
        if s.agent_config.open {
            root = root.child(super::agent_config::agent_config_sheet::<S>(
                &s.agent_config,
                which,
            ));
        }
        if s.provider_keys.open {
            let (w, h) = transcript_window();
            root = root.child(super::provider_keys::provider_keys_sheet::<S>(
                &s.provider_keys,
                which,
                w,
                h,
            ));
        }
        if let Some(file) = s.attachment_preview.clone() {
            let (w, h) = transcript_window();
            root = root.child(attachment_lightbox::<S>(
                &file,
                w,
                h,
                &s.workspace_id,
                &s.chat_id,
                which,
                &s.image_zoom,
                move |s: &mut S| {
                    s.thread_mut(which).attachment_preview = None;
                },
            ));
        }
        if s.document.is_open() {
            let (w, h) = transcript_window();
            root = root.child(super::document_preview::sheet::<S>(
                &s.document,
                which,
                w,
                h,
            ));
        }
    }
    // Native live voice lives in the Stark Island overlay. The browser has
    // no native surface, so it keeps the in-page dialog.
    #[cfg(target_arch = "wasm32")]
    if s.voice.live || s.voice.note.is_some() {
        root = root.child(voice_overlay::<S>(s, which));
    }
    // Artifact Review modal floats above content like the voice overlay.
    if s.artifact_review.is_some() {
        root = root.child(artifact_review_overlay::<S>(s, which));
    }
    root
}

/// Interim dictation bubble (`voice-live-input`): the trailing user bubble
/// while the mic is live. Same Stark user-bubble visuals, no actions — the reference UI
/// renders the interim words as a plain bubble, overwritten per event.
fn voice_live_bubble<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    text: &str,
    max_w: f32,
) -> El {
    let body = if text.trim().is_empty() {
        "Listening…".to_string()
    } else {
        text.to_string()
    };
    let bubble = col()
        .key("voice-live-input-bubble")
        .radius(14.0)
        .linear_gradient(
            145.0_f32.to_radians(),
            [
                (0.0, home_rgba(48.0, 48.0, 51.0, 0.92)),
                (1.0, home_rgba(35.0, 35.0, 38.0, 0.95)),
            ],
        )
        .border(1.0, home_ink("#ffffff17"))
        .border_layout()
        .px(16.0)
        .py(10.0)
        .max_w(max_w)
        .child(
            render_body_styled::<S>(
                s,
                which,
                "voice-live-input",
                &body,
                "#e4e4e7",
                home_body_style(),
            )
            .pt(12.0)
            .pb(12.0),
        );
    row()
        .key("voice-live-input")
        .role("bubble")
        .label("Voice input")
        .w_full()
        .justify_end()
        .child(bubble)
}

/// Voice overlay: dim backdrop + centred card while the mic is live (or a
/// mic note needs acknowledging). Rune `dialog` layer rule — scrim plus a
/// centered panel, backdrop/Esc dismiss via `modal`, no height animation.
/// The card carries the live meter (5 bars from `lit_bars`), the interim
/// words or the note, and Stop/Close.
#[cfg(any(target_arch = "wasm32", test))]
pub fn voice_overlay<S: TranscriptHost + 'static>(s: &RuneTranscriptState, which: Thread) -> El {
    let ink = |hex: &'static str| rune::color::hex(hex).unwrap_or(rune::Color::BLACK);
    let live = s.voice.live;
    let lit = crate::voice::lit_bars(s.voice.level);
    let mut bars = row()
        .key("voice-bars")
        .items_end()
        .justify_center()
        .gap(4.0)
        .h(28.0);
    for n in 0..5 {
        let on = n < lit;
        bars = bars.child(
            rune::el()
                .key(format!("voice-bar-{n}"))
                .w(6.0)
                .h(if on { 26.0 } else { 10.0 })
                .radius(3.0)
                .fill(if on {
                    ink("#e4e4e7")
                } else {
                    home_rgba(255.0, 255.0, 255.0, 0.10)
                }),
        );
    }
    let copy = if live {
        if s.voice.live_text.trim().is_empty() {
            "Speak now…".to_string()
        } else {
            s.voice.live_text.clone()
        }
    } else {
        s.voice.note.clone().unwrap_or_default()
    };
    rune::el()
        .key("voice-overlay")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(rune::Color {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.6,
        })
        .center()
        .modal(true, move |s: &mut S| {
            let t = s.thread_mut(which);
            t.voice.cancel_capture();
            t.voice.note = None;
        })
        .child(
            col()
                .key("voice-card")
                .w(320.0)
                .radius(16.0)
                .fill(ink("#141417"))
                .border(1.0, ink("#ffffff14"))
                .px(20.0)
                .pt(16.0)
                .pb(16.0)
                .gap(10.0)
                .child(
                    row()
                        .key("voice-head")
                        .w_full()
                        .items_center()
                        .child(
                            text(if live {
                                "Listening…".to_string()
                            } else {
                                "Microphone".to_string()
                            })
                            .key("voice-title")
                            .grow(1.0)
                            .font(rune::tok::TextStyle::new(13.0, 700.0))
                            .color(ink("#f4f4f5")),
                        )
                        .child(
                            rune::el()
                                .key("voice-close")
                                .size(16.0, 16.0)
                                .role("button")
                                .focusable(true)
                                .label("Close voice input")
                                .shape(crate::lucide_x(16.0, 2.0, ink("#8a8a93")))
                                .on_press(move |s: &mut S| {
                                    let t = s.thread_mut(which);
                                    t.voice.cancel_capture();
                                    t.voice.note = None;
                                }),
                        ),
                )
                .child(bars)
                .child(
                    text(copy)
                        .key("voice-text")
                        .w_full()
                        .font(rune::tok::TextStyle::new(12.5, 400.0))
                        .color(if live { ink("#e4e4e7") } else { ink("#a1a1aa") }),
                )
                .child(
                    text(if live {
                        "Stop voice input".to_string()
                    } else {
                        "Close".to_string()
                    })
                    .key("voice-stop")
                    .role("button")
                    .focusable(true)
                    .label(if live {
                        "Stop voice input"
                    } else {
                        "Close voice input"
                    })
                    .w_full()
                    .center()
                    .py(9.0)
                    .radius(10.0)
                    .font(rune::tok::TextStyle::new(12.0, 600.0))
                    .color(ink("#0a0a0d"))
                    .fill(ink("#ffffff"))
                    .on_press(move |s: &mut S| {
                        let t = s.thread_mut(which);
                        t.voice.stop_capture();
                        t.voice.note = None;
                    }),
                ),
        )
}

#[cfg(any(test, feature = "rune-snap"))]
#[allow(dead_code)]
fn init_screenshot() -> RuneTranscriptState {
    RuneTranscriptState::screenshot()
}

#[cfg(any(test, feature = "rune-snap"))]
fn apply_screenshot(s: &mut RuneTranscriptState) {
    *s = RuneTranscriptState::screenshot();
}

#[cfg(any(test, feature = "rune-snap"))]
fn apply_settings(s: &mut RuneTranscriptState) {
    *s = RuneTranscriptState::screenshot();
    s.settings.open(s.api_host.clone(), s.api_port);
}

#[cfg(any(test, feature = "rune-snap"))]
fn apply_voice(s: &mut RuneTranscriptState) {
    *s = RuneTranscriptState::screenshot();
    // Deterministic meter proof: preset levels directly (no mic thread in a
    // headless snap; live capture is exercised by the toggle/drain tests).
    s.voice.live = true;
    s.voice.level = 0.6;
}

#[cfg(any(test, feature = "rune-snap"))]
fn apply_stress(s: &mut RuneTranscriptState) {
    *s = RuneTranscriptState::stress();
}

#[cfg(any(test, feature = "rune-snap"))]
fn apply_attachments(s: &mut RuneTranscriptState) {
    *s = attachments_demo();
}

#[cfg(any(test, feature = "rune-snap"))]
fn apply_ask(s: &mut RuneTranscriptState) {
    *s = ask_demo();
}

/// Composer attachment deck proof: image thumbnail (real PNG asset), file and
/// audio chips, the count, amber error line and the attachment-only send key;
/// plus a persisted user turn with message cards.
pub fn attachments_demo() -> RuneTranscriptState {
    let mut s = RuneTranscriptState::new_empty();
    s.live = false;
    s.draft_attachments = vec![
        ChatAttachment {
            id: "demo-plan".to_string(),
            name: "quarterly-plan.pdf".to_string(),
            file_type: "application/pdf".to_string(),
            size: 1_240_000,
            path: String::new(),
            is_image: false,
            url: None,
        },
        ChatAttachment {
            id: String::new(),
            name: "attachment-sample.png".to_string(),
            file_type: "image/png".to_string(),
            size: 667,
            path: concat!(env!("CARGO_MANIFEST_DIR"), "/assets/attachment-sample.png").to_string(),
            is_image: true,
            url: None,
        },
        ChatAttachment {
            id: "demo-voice".to_string(),
            name: "voice-note.wav".to_string(),
            file_type: "audio/wav".to_string(),
            size: 8_844,
            path: concat!(env!("CARGO_MANIFEST_DIR"), "/assets/voice-note.wav").to_string(),
            is_image: false,
            url: None,
        },
    ];
    s.attachments_error = Some("Files must be 20 MB or smaller.".to_string());
    // A persisted user turn exercises the message cards, not just the deck.
    let mut row = RowData::default();
    row.key = "demo-user-attachments".to_string();
    row.role = "user";
    row.body = "Here are the files for this pass.".to_string();
    row.raw_body = row.body.clone();
    row.at = "2026-11-12T12:04:00Z".to_string();
    row.attachments = vec![
        ChatAttachment {
            id: "demo-msg-image".to_string(),
            name: "attachment-sample.png".to_string(),
            file_type: "image/png".to_string(),
            size: 667,
            path: concat!(env!("CARGO_MANIFEST_DIR"), "/assets/attachment-sample.png").to_string(),
            is_image: true,
            url: None,
        },
        ChatAttachment {
            id: "demo-msg-pdf".to_string(),
            name: "quarterly-plan.pdf".to_string(),
            file_type: "application/pdf".to_string(),
            size: 1_240_000,
            path: String::new(),
            is_image: false,
            url: None,
        },
        ChatAttachment {
            id: "demo-msg-audio".to_string(),
            name: "voice-note.wav".to_string(),
            file_type: "audio/wav".to_string(),
            size: 8_844,
            path: concat!(env!("CARGO_MANIFEST_DIR"), "/assets/voice-note.wav").to_string(),
            is_image: false,
            url: None,
        },
    ];
    s.rows.push(row);
    s
}

/// Ask-panel proof: a pending batch with a single-select question (described
/// options) and a multi-select question. Deterministic, no server needed.
pub fn ask_demo() -> RuneTranscriptState {
    let mut s = RuneTranscriptState::new_empty();
    s.title = "Question".to_string();
    s.live = false;
    s.chat_id = "ask-demo".to_string();
    s.ask.batches = vec![crate::ask::AskBatch {
        batch_id: "ask-demo-batch".to_string(),
        chat_id: "ask-demo".to_string(),
        created: 0,
        questions: vec![
            crate::ask::AskQuestion {
                id: "scope".to_string(),
                question: "Which scope should I change?".to_string(),
                detail: Some(
                    "The plan touches the composer and the transcript. Pick the narrower pass if you want a quick review."
                        .to_string(),
                ),
                multi: false,
                options: vec![
                    crate::ask::AskOption {
                        label: "Composer only".to_string(),
                        description: Some("Shared dock, no transcript edits.".to_string()),
                    },
                    crate::ask::AskOption {
                        label: "Composer + transcript".to_string(),
                        description: Some("Full chat pass.".to_string()),
                    },
                ],
            },
            crate::ask::AskQuestion {
                id: "checks".to_string(),
                question: "Which checks should run after the edit?".to_string(),
                detail: None,
                multi: true,
                options: vec![
                    crate::ask::AskOption {
                        label: "cargo test".to_string(),
                        description: None,
                    },
                    crate::ask::AskOption {
                        label: "clippy".to_string(),
                        description: None,
                    },
                    crate::ask::AskOption {
                        label: "wasm32 check".to_string(),
                        description: None,
                    },
                ],
            },
        ],
    }];
    s.ask.bind_visible("ask-demo");
    s
}

/// `poll` hook: drain run frames queued by the transport thread into rows.
/// Returns true when state changed (requests another frame).
/// The shell/standalone poll clock in milliseconds. Views that animate on the
/// app clock (the closing trace body) read this instead of wall time, so a
/// simulated `--at` capture and the real app progress identically.
static FRAME_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn frame_millis() -> u64 {
    FRAME_MS.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn set_frame_millis(ms: u64) {
    // Monotonic: unit-test runtimes poll at 0, and a stale zero must not
    // rewind a clock a test (or a running app) already advanced.
    FRAME_MS.fetch_max(ms, std::sync::atomic::Ordering::Relaxed);
}

pub fn drain_run_inbox(s: &mut RuneTranscriptState, clock: f64, tx: &mut rune::Tx) -> bool {
    set_frame_millis((clock.max(0.0) * 1000.0) as u64);
    let mut changed = false;
    // A canvas tab that opens again lands where it was left. `scroll_key_to`
    // resolves the virtual row even when the list has not mounted it yet.
    if let Some((row, at)) = s.scroll_place.take_restore() {
        if s.rows.iter().any(|message| message.key == row) {
            tx.scroll_key_to(row, at);
            changed = true;
        } else {
            // The row the reader was on left (rewind, delete): follow the
            // end again instead of opening a detached empty viewport.
            s.scroll_place.restoring = false;
            changed = true;
        }
    }
    // The image preview's zoom/pan glide runs on the app poll, like upstream.
    changed |= s.image_zoom.poll(clock, tx);
    changed |= crate::settings::poll_settings(&mut s.settings);
    if s.settings.loading || s.settings.busy || s.settings.backup_busy {
        tx.wake_after(std::time::Duration::from_millis(50));
    }
    // `Markdown.tsx`'s copy button shows the Check for 1.8s.
    // Millis from `clock` (wasm-safe): `Instant::now` panics in the browser.
    let now = crate::clock::now_millis();
    if s.copied_at
        .is_some_and(|at| now.saturating_sub(at) >= 1_800)
    {
        s.copied_code = None;
        s.copied_at = None;
        s.body_rev = s.body_rev.wrapping_add(1);
        changed = true;
    }
    // Message copy (1.5s) and rewind arming (3.2s) are simple expiries.
    let copied_before = s.copied_messages.len();
    s.copied_messages
        .retain(|_, at| now.saturating_sub(*at) < 1_500);
    let armed_before = s.rewind_armed.len();
    s.rewind_armed
        .retain(|_, at| now.saturating_sub(*at) < 3_200);
    if s.copied_messages.len() != copied_before || s.rewind_armed.len() != armed_before {
        changed = true;
    }
    if !s.copied_messages.is_empty() || !s.rewind_armed.is_empty() {
        tx.wake_after(std::time::Duration::from_millis(50));
    }
    // Detaching the live run may leave the view at rest, so keep a poll
    // ticket alive until the blocking `/rewind` result lands.
    if s.rewind_inbox.is_some() {
        tx.wake_after(std::time::Duration::from_millis(50));
    }
    // Drill fetch in flight: keep polling until the child history lands.
    if s.drill_inbox.is_some() {
        tx.wake_after(std::time::Duration::from_millis(50));
    }
    changed |= crate::document_preview::poll(s, tx);
    if poll_subagent(s) {
        changed = true;
    }
    // Undo request in flight: keep polling until its status lands.
    if s.artifact_undo_inbox.is_some() {
        tx.wake_after(std::time::Duration::from_millis(50));
    }
    if poll_artifact_undo(s) {
        changed = true;
    }
    // Voice levels ride the same poll at 60fps steps.
    changed |= s.voice.drain(1.0 / 60.0);
    // `/rewind` result: fetched history replaces the detached live rows.
    match s.rewind_inbox.as_ref().map(|rx| rx.try_recv()) {
        Some(Ok(Ok(result))) => {
            s.rewind_inbox = None;
            apply_rewind(s, result);
            changed = true;
        }
        Some(Ok(Err(_message))) => {
            // No visible error banner in the reference UI's HouseChat.
            s.rewind_inbox = None;
            changed = true;
        }
        Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
            s.rewind_inbox = None;
            changed = true;
        }
        Some(Err(std::sync::mpsc::TryRecvError::Empty)) | None => {}
    }
    while let Some(frame) = s.inbox.as_ref().and_then(|rx| rx.try_recv().ok()) {
        crate::stream::apply_frame(s, &frame);
        changed = true;
    }
    if changed {
        // Sender gone and queue empty: run over, drop the inbox so idle frames
        // stop polling a dead channel.
        let dead = s.inbox.as_ref().is_some_and(|rx| {
            matches!(
                rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Disconnected)
            )
        });
        if dead {
            s.inbox = None;
            // A closed channel without a terminal frame is a transport
            // failure, never success. The driver confirms against
            // `/api/runs/active` and replays `/log` before it ends cleanly.
            if s.aborting {
                s.aborting = false;
                s.refresh_chat = Some((s.workspace_id.clone(), s.chat_id.clone()));
                changed = true;
            } else if s.live {
                finalize_run(
                    s,
                    Some(
                        "Lost the run feed and could not confirm whether the run finished. Reopen the chat to refresh."
                            .to_string(),
                    ),
                    false,
                );
                changed = true;
            }
        }
    }
    // Voice levels ride the same poll at 60fps steps.
    changed |= s.voice.drain(1.0 / 60.0);
    // Finished utterance (`pipeline-start`): stage the canonical prompt into
    // The composer draft, like the reference UI's `voiceInputText` dock effect. Runs
    // after `drain` so this frame's final is staged immediately.
    if let Some(prompt) = s.voice.take_final() {
        if !prompt.trim().is_empty() {
            // Amend in place: the dictation lands with the caret at the end,
            // shaping and undo history stay intact instead of a hard replace.
            s.edit.amend_text(prompt);
        }
        changed = true;
    }
    changed
}

/// AppSpec for headless `--snap` / windowed runs. Boots the production
/// empty thread; demo scenes register only under `rune-snap` (snap
/// binaries), never in the shipped app.
pub fn spec() -> AppSpec<RuneTranscriptState> {
    // Parity self-check (debug only, snap builds): the pure window math must
    // cover the whole screenshot scene in its 720pt viewport.
    #[cfg(any(test, feature = "rune-snap"))]
    debug_assert!({
        use stark_kit::transcript::{realize, OVERSCAN};
        let rows = RuneTranscriptState::screenshot().transcript_rows();
        let w = realize(&rows, 0.0, 720.0, OVERSCAN);
        w.start == 0 && w.end == rows.len()
    });
    type SceneFn = fn(&mut RuneTranscriptState);
    #[cfg(any(test, feature = "rune-snap"))]
    let scenes: &[(&str, SceneFn)] = &[
        ("screenshot", apply_screenshot),
        ("stress", apply_stress),
        ("settings", apply_settings),
        ("voice", apply_voice),
        ("attachments", apply_attachments),
        ("ask", apply_ask),
    ];
    #[cfg(not(any(test, feature = "rune-snap")))]
    let scenes: &[(&str, SceneFn)] = &[];
    AppSpec {
        scenes,
        poll: Some(|s, clock, tx| {
            let changed = drain_run_inbox(s, clock, tx);
            changed | crate::canonical_host::poll_transcript(s, clock, tx)
        }),
        setup: Some(crate::canonical_host::setup_transcript),
        fonts: &[include_bytes!("../assets/InterVariable.ttf")],
        families: ("Inter", "ui-monospace"),
        ..AppSpec::new(
            "Stark Transcript",
            (468.0, 720.0),
            RuneTranscriptState::new_empty,
            transcript_view,
        )
    }
}

/// Run headless (`--snap` renders PNG with the real wgpu renderer) or windowed
/// when no snap flag is present.
pub fn run_headless_or_windowed(extra_args: Vec<String>) {
    let app = rune::App::new(spec()).args(extra_args);
    app.run();
}

#[cfg(test)]
mod tests {
    /// Canonical-timeline assertions find rendered *text*, not Stark's
    /// retired row keys: upstream owns row keys/layout now. Bidi isolates
    /// (U+2066..U+2069) and narrow no-break spaces are stripped so text
    /// split around inline runs still matches whole phrases.
    fn has_text(rt: &rune::Runtime<RuneTranscriptState>, needle: &str) -> bool {
        rt.elements().iter().any(|e| {
            e.text.as_deref().is_some_and(|t| {
                let cleaned: String = t
                    .chars()
                    .filter(|c| !matches!(c, '\u{2066}'..='\u{2069}' | '\u{202f}'))
                    .collect();
                cleaned.contains(needle)
            })
        })
    }

    fn find_text(rt: &rune::Runtime<RuneTranscriptState>, needle: &str) -> Option<(f32, f32)> {
        let element = rt.elements().into_iter().find(|e| {
            e.text.as_deref().is_some_and(|t| {
                let cleaned: String = t
                    .chars()
                    .filter(|c| !matches!(c, '\u{2066}'..='\u{2069}' | '\u{202f}'))
                    .collect();
                cleaned.contains(needle)
            })
        })?;
        rt.find(&element.path)
    }

    #[test]
    fn usage_totals_rebuild_from_history_rows() {
        use super::*;
        let mut thread = RuneTranscriptState::screenshot();
        thread.model = "deepseek-v4.1-flash".to_string();
        thread.rows[1].has_usage = true;
        thread.rows[1].tokens_in = 1_240;
        thread.rows[1].tokens_out = 86;
        thread.rows[1].run_usage = Some(RunUsage {
            input: 1_240,
            output: 86,
            cache_hit: 1_000,
            cost: 0.012,
        });
        thread.sync_usage_from_rows();
        assert_eq!(thread.usage.input, 1_240);
        assert_eq!(thread.usage.output, 86);
        assert_eq!(thread.usage.cache_hit, 1_000);
        assert!((thread.usage.cost - 0.012).abs() < 1e-9);
        // Context is the last usage-bearing call.
        assert_eq!(thread.usage.active, 1_240);
        assert_eq!(thread.usage.calls.len(), 1);
    }

    #[test]
    fn canonical_copy_actions_on_user_and_agent_rows() {
        use super::*;
        use rune::{Env, Runtime};
        let mut init = RuneTranscriptState::screenshot();
        init.live = false;
        init.chat_ready = true; // saved chat: Fork enables in the menu
        init.rows = vec![
            RowData {
                key: "short-user".to_string(),
                role: "user",
                body: "hello".to_string(),
                at: "2026-11-24T10:00:00Z".to_string(),
                ..RowData::default()
            },
            RowData {
                key: "short-agent".to_string(),
                role: "agent",
                body: "Hi.".to_string(),
                final_text: "Hi.".to_string(),
                at: "2026-11-24T10:00:02Z".to_string(),
                has_usage: true,
                tokens_in: 12,
                tokens_out: 3,
                run_usage: Some(RunUsage {
                    input: 12,
                    output: 3,
                    ..RunUsage::default()
                }),
                ..RowData::default()
            },
        ];
        fn home_view(s: &RuneTranscriptState, cx: &mut Cx<RuneTranscriptState>) -> El {
            // Mirror the app roots: canonical overlays + drawn popups ride
            // alongside the transcript body.
            let pal = session_view::palette::pal(true);
            home_transcript_body::<RuneTranscriptState>(s, Thread::Main, 468.0, 720.0, false)
                .children(session_view::overlays(s, &pal, cx))
                .children(opencode_ui::popup::view(s, &pal))
        }
        let mut rt = Runtime::new(init, home_view, (900.0, 700.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(has_text(&rt, "hello"), "user bubble renders");
        assert!(has_text(&rt, "Hi."), "agent answer renders");
        assert!(
            !rt.find_all_by_role("button", "Copy response").is_empty(),
            "agent footer copy mounted"
        );
        // The user bubble's corner chevron ("More actions") opens the
        // canonical popup menu: Copy / Fork / Undo-or-Revert, wired to
        // Stark's fork/rewind flows.
        let mut buttons = rt.find_all_by_role("button", "More actions");
        assert!(
            !buttons.is_empty(),
            "user menu chevron mounted ({} buttons)",
            rt.elements()
                .iter()
                .filter(|e| e.role == "button")
                .map(|e| e.label.clone().unwrap_or_default())
                .collect::<Vec<_>>()
                .join(",")
        );
        let path = buttons.remove(0).path.clone();
        rt.click(&path);
        rt.frame(0.0);
        rt.settle_all();
        rt.frame(0.0);
        let item = |rt: &Runtime<RuneTranscriptState>, label: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.label.as_deref() == Some(label))
                .map(|e| e.path.clone())
        };
        assert!(item(&rt, "Copy message").is_some(), "menu copy mounted");
        assert!(item(&rt, "Fork from here").is_some(), "menu fork mounted");
        assert!(
            item(&rt, "Undo").is_some(),
            "latest prompt offers Undo (not Revert)"
        );
        // Fork from the menu starts Stark's fork flow for this prompt.
        let fork_path = item(&rt, "Fork from here").expect("fork item");
        rt.click(&fork_path);
        rt.frame(0.0);
        assert_eq!(
            rt.state.fork_busy.as_deref(),
            Some("short-user"),
            "fork starts from the menu"
        );
    }

    #[test]
    fn conversation_rail_rides_the_canonical_viewport() {
        use super::*;
        use rune::{Env, Runtime};
        let mut init = RuneTranscriptState::screenshot();
        init.live = false;
        init.rows = (0..8)
            .map(|i| RowData {
                key: format!("u{i}"),
                role: "user",
                body: format!("message {i}"),
                at: "2026-11-24T10:00:00Z".to_string(),
                ..RowData::default()
            })
            .collect();
        fn home_view(s: &RuneTranscriptState, _cx: &mut Cx<RuneTranscriptState>) -> El {
            home_transcript_body::<RuneTranscriptState>(s, Thread::Main, 468.0, 720.0, false)
        }
        let mut rt = Runtime::new(init, home_view, (900.0, 700.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();
        rt.frame(0.0);
        for slot in 0..6 {
            assert!(
                rt.find(&format!("conversation-mark-{slot}")).is_some(),
                "six newest ticks mount (slot {slot})"
            );
        }
        assert!(
            rt.find("conversation-mark-6").is_none(),
            "only the newest six ticks mount"
        );
    }

    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn clock_shapes() {
        // The clock is local time (the reference UI `toLocaleTimeString`), so only the
        // shape is timezone-independent; the date math itself is covered by
        // `day_label_groups_a_fresh_stamp_as_today`.
        for iso in [
            "2026-11-09T14:44:00Z",
            "2026-11-09T00:05:00Z",
            "2026-11-09T12:00:00Z",
        ] {
            let value = clock(iso);
            assert_eq!(value.len(), 8, "{iso} → {value}");
            assert!(
                value.ends_with(" AM") || value.ends_with(" PM"),
                "{iso} → {value}"
            );
        }
        assert_eq!(clock(""), "");
        assert_eq!(clock("garbage"), "");
        // Naive stamps are local wall time (the reference UI `new Date()`), not UTC.
        assert_eq!(clock("2026-11-09T14:44:00"), "02:44 PM");
        assert_eq!(day_label("2026-11-01T14:44:00"), "Nov 1");
    }

    #[test]
    fn day_label_groups_a_fresh_stamp_as_today() {
        let iso = now_iso();
        assert_eq!(day_key(&iso).len(), 10);
        assert_eq!(day_label(&iso), "Today");
    }

    #[test]
    fn now_iso_roundtrips_through_agents_relative_time() {
        // Same wire shape the server emits; the agents helper parses it.
        let iso = now_iso();
        assert!(iso.len() >= 20 && iso.ends_with('Z'));
        assert_eq!(crate::agents::relative_time(&iso), "just now");
        assert_eq!(clock(&iso).len(), 8);
    }

    #[test]
    fn transcript_commits_and_rows_are_findable() {
        let env = Env::new(true, 2.0);
        let mut rt = Runtime::new(
            RuneTranscriptState::screenshot(),
            transcript_view,
            (468.0, 720.0),
            env,
        );
        rt.frame(0.0);
        // Canonical rows lay out under upstream keys; assert rendered text.
        assert!(
            has_text(&rt, "can you use a music api"),
            "user row laid out"
        );
        assert!(has_text(&rt, "massive green day"), "agent row laid out");
        assert!(rt.find("composer-card").is_some());
        assert!(rt.find("composer-input").is_some());
        // The screenshot scene is mid-run (`live: true`), so the dock shows
        // Stop, not Send (`.send-button.stop`).
        assert!(rt.find("composer-stop").is_some());
        assert!(rt.find("composer-send").is_none());
        // PromptDock toolbar: run target, usage orb, provider pill.
        for key in [
            "composer-target",
            "composer-target-local",
            "composer-target-cloud",
            "composer-usage",
            "composer-provider",
            "composer-div",
        ] {
            assert!(rt.find(key).is_some(), "{key} mounted");
        }
        let keys: Vec<String> = rt
            .elements()
            .into_iter()
            .filter_map(|element| element.key)
            .collect();
        assert!(
            keys.iter().any(|key| key.ends_with("-usage-value")),
            "the usage number is a rolling text node"
        );
        assert!(
            keys.iter()
                .any(|key| key.starts_with("composer-provider-mark-")),
            "the provider pill carries a mark"
        );
    }

    #[test]
    fn provider_parses_opencode_label_and_warns_without_key() {
        let v = serde_json::json!({
            "provider": "opencode", "provider_label": "x",
            "base_url": "http://x", "model_flash": "m",
            "has_key": false, "health": {},
        });
        let p = ProviderState::from_json(&v);
        // Gateway id wins over the label; missing key warns.
        assert_eq!(p.label, "OpenCode Go");
        assert!(p.warn);
        let ok = ProviderState::from_json(&serde_json::json!({
            "provider": "deepseek", "provider_label": "DeepSeek",
            "has_key": true, "health": {},
        }));
        assert_eq!(ok.label, "DeepSeek");
        assert!(!ok.warn);
        let sick = ProviderState::from_json(&serde_json::json!({
            "provider": "deepseek", "has_key": true,
            "health": {"deepseek": "boom"},
        }));
        assert!(sick.warn);
    }

    #[test]
    fn model_menu_lists_and_picks() {
        let env = Env::new(true, 1.0);
        let mut init = RuneTranscriptState::screenshot();
        init.live = false;
        init.models = vec![
            ModelOption {
                id: "m1".to_string(),
                name: "Model One".to_string(),
                context: 0,
            },
            ModelOption {
                id: "m2".to_string(),
                name: "Model Two".to_string(),
                context: 0,
            },
        ];
        init.models_ok = true;
        init.model = "m1".to_string();
        let mut rt = Runtime::new(init, transcript_view, (468.0, 800.0), env);
        rt.frame(0.0);
        // Provider pill + model trigger both mount (ChatView twin).
        assert!(rt.find("composer-provider").is_some());
        assert!(rt.find("composer-model-trigger").is_some());
        assert!(rt.find("composer-model-menu").is_none());
        let (x, y) = rt.find("composer-model-trigger").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for _ in 0..5 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.state.model_open, "trigger opens menu");
        for key in [
            "composer-model-menu",
            "composer-model-Automatic Fallback",
            "composer-model-m1",
            "composer-model-m2",
        ] {
            assert!(rt.find(key).is_some(), "{key} mounted");
        }
        // Pick switches the model and closes the menu (onModelChange).
        let (x, y) = rt.find("composer-model-m2").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for _ in 0..5 {
            rt.frame(1.0 / 60.0);
        }
        assert_eq!(rt.state.model, "m2");
        assert!(!rt.state.model_open);
    }

    #[test]
    fn dock_target_flips_and_usage_opens() {
        let env = Env::new(true, 1.0);
        let mut init = RuneTranscriptState::screenshot();
        init.live = false;
        let mut rt = Runtime::new(init, transcript_view, (468.0, 800.0), env);
        rt.frame(0.0);
        assert_eq!(rt.state.run_target, "local");
        let (x, y) = rt.find("composer-target-cloud").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for _ in 0..5 {
            rt.frame(1.0 / 60.0);
        }
        assert_eq!(rt.state.run_target, "cloud", "toggle flips target");
        // Usage popover opens on orb tap with zeroed rows.
        assert!(rt.find("composer-usage-popover").is_none());
        let (x, y) = rt.find("composer-usage").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for _ in 0..5 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.state.usage_open, "orb toggles popover");
        for key in [
            "composer-usage-popover",
            "composer-usage-cost",
            "composer-usage-tokens",
            "composer-usage-context",
            "composer-usage-cache",
        ] {
            assert!(rt.find(key).is_some(), "{key} mounted");
        }
    }

    #[test]
    fn dead_run_shows_send_again() {
        let env = Env::new(true, 1.0);
        let mut init = RuneTranscriptState::screenshot();
        init.live = false;
        let mut rt = Runtime::new(init, transcript_view, (468.0, 800.0), env);
        rt.frame(0.0);
        assert!(rt.find("composer-send").is_some());
        assert!(rt.find("composer-stop").is_none());
    }

    #[test]
    fn notes_button_opens_sheet_and_add_form() {
        let env = Env::new(true, 1.0);
        let mut init = RuneTranscriptState::screenshot();
        init.live = false;
        let mut rt = Runtime::new(init, transcript_view, (468.0, 800.0), env);
        rt.frame(0.0);
        assert!(rt.find("notes-open").is_some(), "notes button mounted");
        assert!(rt.find("notes-overlay").is_none());
        let (x, y) = rt.find("notes-open").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for _ in 0..5 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.state.thread(Thread::Main).notes.open, "sheet opens");
        assert!(rt.find("notes-overlay").is_some(), "overlay mounts");
        assert!(rt.find("notes-card").is_some());
        // Add form toggles (worker fails with no server — form still mounts).
        let (x, y) = rt.find("notes-add").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for _ in 0..5 {
            rt.frame(1.0 / 60.0);
        }
        for key in ["notes-form", "notes-title-input", "notes-save"] {
            assert!(rt.find(key).is_some(), "{key} mounted");
        }
    }

    #[test]
    fn typing_in_composer_edits_live_field() {
        use rune::{Key, KeyEvent, Mods};
        let env = Env::new(true, 2.0);
        let mut init = RuneTranscriptState::screenshot();
        init.edit = TextEdit::new("");
        init.edit.focused = true;
        let mut rt = Runtime::new(init, transcript_view, (468.0, 720.0), env);
        rt.frame(0.0);
        for ch in ["h", "i"] {
            rt.key(KeyEvent {
                key: Key::Text(ch.to_string()),
                mods: Mods::default(),
            });
            rt.frame(0.0);
        }
        assert_eq!(rt.state.edit.text, "hi");
    }

    #[test]
    fn enter_submits_staged_prompt() {
        use rune::{Key, KeyEvent, Mods};
        let env = Env::new(true, 2.0);
        let mut init = RuneTranscriptState::screenshot();
        init.edit = TextEdit::new("hello agent");
        init.edit.focused = true;
        init.live = false;
        init.api_port = 1;
        let n = init.rows.len();
        let mut rt = Runtime::new(init, transcript_view, (468.0, 720.0), env);
        rt.frame(0.0);
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: Mods::default(),
        });
        rt.frame(0.0);
        assert_eq!(rt.state.rows.len(), n + 2);
        assert_eq!(rt.state.rows[n].body, "hello agent");
        assert_eq!(rt.state.rows[n + 1].key, crate::stream::LIVE_ROW_KEY);
        assert!(rt.state.rows[n + 1].is_streaming);
        assert!(rt.state.live);
        assert!(rt.state.edit.text.is_empty());
    }

    #[test]
    fn shift_enter_inserts_a_newline_instead_of_sending() {
        use rune::{Key, KeyEvent, Mods};
        let env = Env::new(true, 2.0);
        let mut init = RuneTranscriptState::screenshot();
        init.edit = TextEdit::new("hello".to_string());
        init.edit.focused = true;
        init.live = false;
        init.api_port = 1;
        let n = init.rows.len();
        let mut rt = Runtime::new(init, transcript_view, (468.0, 720.0), env);
        rt.frame(0.0);
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: Mods {
                shift: true,
                ..Mods::default()
            },
        });
        rt.frame(0.0);
        assert_eq!(rt.state.rows.len(), n);
        assert!(rt.state.edit.text.contains('\n'));
        assert!(!rt.state.live);
    }

    #[test]
    fn send_while_live_is_a_noop() {
        let mut s = RuneTranscriptState::screenshot();
        s.live = true;
        let n = s.rows.len();
        crate::rune_transcript::stage_send_prompt(&mut s, "second".to_string());
        assert_eq!(s.rows.len(), n);
        assert_eq!(s.pending_saves.len(), 0);
    }

    #[test]
    fn send_tap_stages_prompt_and_marks_live() {
        let env = Env::new(true, 2.0);
        let mut init = RuneTranscriptState::screenshot();
        init.edit = TextEdit::new("hello agent");
        init.live = false;
        // Closed port: the spawned run thread fails into the undrained channel
        // (Runtime::new wires no poll), so staging assertions stay exact and no
        // real server is ever touched.
        init.api_port = 1;
        let n = init.rows.len();
        let mut rt = Runtime::new(init, transcript_view, (468.0, 720.0), env);
        rt.frame(0.0);
        let (x, y) = rt.find("composer-send").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(rt.state.rows.len(), n + 2);
        assert_eq!(rt.state.rows[n].role, "user");
        assert_eq!(rt.state.rows[n].body, "hello agent");
        assert_eq!(rt.state.rows[n + 1].key, crate::stream::LIVE_ROW_KEY);
        assert!(rt.state.live);
        assert!(rt.state.edit.text.is_empty());
        assert!(
            has_text(&rt, "hello agent"),
            "staged prompt renders as a user bubble"
        );
        assert!(rt.state.inbox.is_some(), "run thread owns the inbox");
    }

    #[test]
    fn poll_drain_applies_queued_frames_and_drops_dead_inbox() {
        use crate::stream::SseFrame;
        let mut s = RuneTranscriptState::screenshot();
        let n = s.rows.len();
        let (tx, rx) = std::sync::mpsc::channel();
        s.inbox = Some(rx);
        tx.send(SseFrame::new(
            "delta",
            serde_json::json!({"kind":"text","text":"hi"}),
        ))
        .unwrap();
        tx.send(SseFrame::new("done", serde_json::json!({"status":"ok"})))
            .unwrap();
        drop(tx);
        let mut run_tx = rune::Tx::default();
        assert!(drain_run_inbox(&mut s, 0.0, &mut run_tx));
        assert_eq!(s.rows.len(), n + 1);
        assert_eq!(s.rows.last().unwrap().body, "hi");
        assert!(!s.live);
        assert!(s.inbox.is_none(), "dead inbox dropped");
        assert!(!drain_run_inbox(&mut s, 1.0, &mut run_tx));
    }

    #[test]
    fn settings_opens_closes_and_traps_background() {
        use rune::{Key, KeyEvent, Mods};
        let env = Env::new(true, 2.0);
        // Dead run: the dock shows Send, so the backdrop-tap half of this
        // test exercises the send path, not Stop.
        let mut init = RuneTranscriptState::screenshot();
        init.live = false;
        let mut rt = Runtime::new(init, transcript_view, (468.0, 720.0), env);
        rt.frame(0.0);
        assert!(rt.find("settings-card").is_none());
        // Open from the title bar.
        let (x, y) = rt.find("settings-open").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(rt.state.settings.open);
        for key in ["settings-card", "settings-title", "settings-close"] {
            assert!(rt.find(key).is_some(), "{key} mounted");
        }
        // Background is inert: tapping send dismisses the sheet (backdrop)
        // instead of staging a row.
        let n = rt.state.rows.len();
        let (sx, sy) = rt.find("composer-send").unwrap();
        rt.pointer_down(sx, sy);
        rt.pointer_up(sx, sy);
        rt.frame(0.0);
        assert!(!rt.state.settings.open, "backdrop press dismisses");
        assert_eq!(rt.state.rows.len(), n, "no row staged behind the modal");
        // Reopen, then Escape dismisses via the modal machinery.
        let (x, y) = rt.find("settings-open").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(rt.state.settings.open);
        rt.key(KeyEvent {
            key: Key::Escape,
            mods: Mods::default(),
        });
        rt.frame(0.0);
        assert!(!rt.state.settings.open, "Escape dismisses");
    }

    #[test]
    fn voice_toggle_arms_without_capturing() {
        let env = Env::new(true, 2.0);
        let mut rt = Runtime::new(
            RuneTranscriptState::screenshot(),
            transcript_view,
            (468.0, 720.0),
            env,
        );
        rt.frame(0.0);
        assert!(!rt.state.voice.live);
        assert!(!rt.state.voice.armed);
        let (x, y) = rt.find("composer-voice").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        // The dock arms live mode deterministically on any hardware: models
        // warm and the orbit renders, but the mic never opens here.
        assert!(rt.state.voice.armed, "voice state: {:?}", rt.state.voice);
        assert!(
            !rt.state.voice.live,
            "arming never captures: {:?}",
            rt.state.voice
        );
        assert!(
            rt.find("composer-voice-bars").is_some(),
            "armed bars render"
        );
        assert!(
            rt.find("composer-voice-border").is_some(),
            "armed border orbit renders"
        );
        let (x2, y2) = rt.find("composer-voice").unwrap();
        rt.pointer_down(x2, y2);
        rt.pointer_up(x2, y2);
        for _ in 0..5 {
            rt.frame(1.0 / 60.0);
        }
        assert!(!rt.state.voice.armed);
        assert!(!rt.state.voice.live);
        assert!(
            rt.find("composer-voice-bars").is_none(),
            "armed bars leave with live mode"
        );
        assert!(
            rt.find("composer-voice-border").is_none(),
            "border orbit leaves with live mode"
        );
    }

    #[test]
    fn voice_drain_applies_levels_and_errors() {
        use crate::voice::{VoiceBus, VoiceMsg};
        let mut bus = VoiceBus::default();
        let (tx, rx) = std::sync::mpsc::channel();
        bus.rx = Some(rx);
        bus.live = true;
        tx.send(VoiceMsg::Level(0.6)).unwrap();
        assert!(bus.drain(0.016));
        // Fresh peak attacked to 0.6, then one idle-decay step (0.016s × 1.5).
        assert!((bus.level - 0.576).abs() < 1e-4, "{}", bus.level);
        assert_eq!(crate::voice::lit_bars(bus.level), 3);
        tx.send(VoiceMsg::Error("no microphone found".to_string()))
            .unwrap();
        drop(tx);
        assert!(bus.drain(0.016));
        assert!(!bus.live);
        assert_eq!(bus.note.as_deref(), Some("no microphone found"));
        assert_eq!(bus.level, 0.0);
    }

    #[test]
    fn markdown_code_block_mounts_in_row() {
        let env = Env::new(true, 2.0);
        let mut rt = Runtime::new(
            RuneTranscriptState::screenshot(),
            transcript_view,
            (468.0, 720.0),
            env,
        );
        rt.frame(0.0);
        assert!(has_text(&rt, "massive green day"), "paragraph renders");
        assert!(has_text(&rt, "track is running"), "code block renders");
    }

    #[test]
    fn attachment_deck_mounts_and_remove_wires() {
        let env = Env::new(true, 2.0);
        let mut init = RuneTranscriptState::screenshot();
        init.live = false;
        init.draft_attachments = vec![
            ChatAttachment {
                id: "att-1".to_string(),
                name: "notes.md".to_string(),
                file_type: "text/markdown".to_string(),
                size: 2048,
                path: String::new(),
                is_image: false,
                url: None,
            },
            ChatAttachment {
                id: String::new(),
                name: "photo.png".to_string(),
                file_type: "image/png".to_string(),
                size: 4096,
                path: "no-such-photo.png".to_string(),
                is_image: true,
                url: None,
            },
            ChatAttachment {
                id: String::new(),
                name: "notes.md".to_string(),
                file_type: "text/plain; charset=utf-8".to_string(),
                size: 512,
                path: String::new(),
                is_image: false,
                url: None,
            },
        ];
        let mut rt = Runtime::new(init, transcript_view, (468.0, 720.0), env);
        rt.frame(0.0);
        for key in [
            "composer-attachment-deck",
            "composer-file-att-1",
            "composer-file-local-1",
            "composer-file-local-2",
            "composer-file-thumb-local-1",
            "composer-file-thumb-local-2",
            "composer-attachment-add",
            "composer-attachment-count",
        ] {
            assert!(rt.find(key).is_some(), "{key} mounted");
        }
        // Local draft cards have no upload id yet; the index keeps their
        // thumbs and copy blocks keyed uniquely.
        assert!(rt.find("composer-file-thumb-").is_none());
        // Attachments count as content: the violet send arrow, not Stop.
        assert!(rt.find("composer-send").is_some());
        assert!(rt.find("composer-stop").is_none());
        // Remove the local card (index target) then the restored upload.
        let (x, y) = rt.find("composer-file-remove-local-1").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(rt.state.draft_attachments.len(), 2);
        assert_eq!(rt.state.draft_attachments[0].id, "att-1");
        assert_eq!(rt.state.draft_attachments[1].name, "notes.md");
        // The surviving local pick reindexes from 2 to 1.
        let (x, y) = rt.find("composer-file-remove-local-1").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(rt.state.draft_attachments.len(), 1);
        assert_eq!(rt.state.draft_attachments[0].id, "att-1");
        let (x, y) = rt.find("composer-file-remove-att-1").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(rt.state.draft_attachments.is_empty());
        assert!(rt.find("composer-attachment-deck").is_none());
        assert!(rt.find("composer-file-att-1").is_none());
        // The empty deck drops back to the disabled arrow, never Stop.
        assert!(rt.find("composer-send").is_some());
        assert!(rt.find("composer-stop").is_none());
    }

    /// The home transcript with the shell's root lightbox, for tests that need
    /// The persisted user-row cards (the standalone sheet body has none).
    fn home_attachments_view(s: &RuneTranscriptState, _cx: &mut Cx<RuneTranscriptState>) -> El {
        let mut root = col().key("test-home-root").w_full().h_full().fill(bg());
        root = root.child(home_transcript_body::<RuneTranscriptState>(
            s,
            Thread::Main,
            468.0,
            720.0,
            false,
        ));
        if let Some(file) = s.attachment_preview.clone() {
            root = root.child(attachment_lightbox::<RuneTranscriptState>(
                &file,
                468.0,
                720.0,
                &s.workspace_id,
                &s.chat_id,
                Thread::Main,
                &s.image_zoom,
                |s: &mut RuneTranscriptState| {
                    s.attachment_preview = None;
                },
            ));
        }
        root
    }

    #[test]
    #[allow(clippy::redundant_closure)]
    fn image_zoom_promotes_above_fit_and_returns() {
        let mut zoom = rune_kit::ImageZoom::new();
        let kit = rune_kit::Kit::neutral(true);
        let preview = rune_kit::Preview::new(
            |zoom: &mut rune_kit::ImageZoom| zoom,
            [96.0, 72.0],
            rune::el().key("zoom-test-image").size(96.0, 72.0),
        );
        let _ = preview.build(&zoom, &kit, [468.0, 720.0], true);
        let mut tx = rune::Tx::default();
        zoom.zoom_in(&mut tx);
        for i in 0..40 {
            zoom.poll(i as f64 * 0.02, &mut tx);
        }
        assert!(zoom.zoomed(), "zoom-in promotes the image above fit");
        zoom.fit(&mut tx);
        for i in 0..40 {
            zoom.poll(0.8 + i as f64 * 0.02, &mut tx);
        }
        assert!(!zoom.zoomed(), "fit returns the image to its frame");
    }

    #[test]
    fn attachment_limits_match_promptdock() {
        let dir = std::env::temp_dir().join(format!(
            "stark-attach-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let paths: Vec<std::path::PathBuf> = (0..10)
            .map(|i| {
                let path = dir.join(format!("f{i}.txt"));
                std::fs::write(&path, b"x").unwrap();
                path
            })
            .collect();
        let mut s = RuneTranscriptState::screenshot();
        s.draft_attachments.clear();
        add_attachment_paths(&mut s, &paths);
        assert_eq!(s.draft_attachments.len(), MAX_ATTACHMENTS);
        assert_eq!(
            s.attachments_error.as_deref(),
            Some("You can attach up to 8 files at once.")
        );
        // Duplicates are dropped and re-report the cap, like the reference UI's
        // `next.length < current.length + valid.length` check.
        add_attachment_paths(&mut s, &paths[..1]);
        assert_eq!(s.draft_attachments.len(), MAX_ATTACHMENTS);
        assert_eq!(
            s.attachments_error.as_deref(),
            Some("You can attach up to 8 files at once.")
        );
        remove_draft_attachment(&mut s, "local:0");
        assert_eq!(s.draft_attachments.len(), MAX_ATTACHMENTS - 1);
        assert!(s.attachments_error.is_none(), "cap note clears");
        // Unknown ids are a no-op.
        remove_draft_attachment(&mut s, "att-missing");
        assert_eq!(s.draft_attachments.len(), MAX_ATTACHMENTS - 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rewind_truncates_before_clicked_and_restores_draft() {
        let mut s = RuneTranscriptState::screenshot();
        s.live = true;
        s.aborting = true;
        s.run_started_ms = Some(1.0);
        s.refresh_list = false;
        s.rewind_armed
            .insert("u2".to_string(), crate::clock::now_millis());
        s.attachment_preview = Some(ChatAttachment {
            id: "old".to_string(),
            name: "old.png".to_string(),
            file_type: "image/png".to_string(),
            size: 1,
            path: String::new(),
            is_image: true,
            url: None,
        });
        let restored = ChatAttachment {
            id: "pdf-1".to_string(),
            name: "quarterly-plan.pdf".to_string(),
            file_type: "application/pdf".to_string(),
            size: 1_240_000,
            path: String::new(),
            is_image: false,
            url: None,
        };
        let row = |key: &str, role: &str, body: &str| ChatMsgRow {
            key: key.to_string(),
            role: role.to_string(),
            body: body.to_string(),
            raw_body: body.to_string(),
            ..ChatMsgRow::default()
        };
        apply_rewind(
            &mut s,
            RewindOk {
                row_id: "u2".to_string(),
                prompt: "edited prompt".to_string(),
                attachments: vec![restored.clone()],
                rows: vec![
                    row("u1", "user", "first"),
                    row("a1", "agent", "answer"),
                    row("u2", "user", "clicked"),
                    row("a2", "agent", "after"),
                ],
            },
        );
        // Everything from the clicked message on is gone, like the reference UI's
        // defensive slice before `message_id`.
        assert_eq!(s.rows.len(), 2);
        assert_eq!(s.rows[0].key, "u1");
        assert_eq!(s.rows[1].key, "a1");
        assert_eq!(s.edit.text, "edited prompt");
        assert_eq!(s.draft_attachments, vec![restored]);
        assert!(s.attachments_error.is_none());
        assert!(s.attachment_preview.is_none());
        assert!(s.rewind_armed.is_empty());
        assert!(!s.live);
        assert!(!s.aborting);
        assert!(s.run_started_ms.is_none());
        assert!(s.refresh_list);
    }

    #[test]
    fn stress_frame_mounts_tail_window_only() {
        use stark_kit::transcript::{realize, OVERSCAN};
        let s = RuneTranscriptState::stress();
        let rows = s.transcript_rows();
        assert_eq!(rows.len(), 10_000);
        // stick_bottom opens at the end: the pure window at the bottom offset
        // must be a small tail window, agreeing with Rune's mounted window.
        let total: f64 = rows.iter().map(|r| r.height() as f64).sum();
        let w = realize(&rows, total, 900.0, OVERSCAN);
        assert_eq!(w.end, 10_000);
        assert!(w.end - w.start < 60, "overscanned tail only: {w:?}");
        let env = Env::new(true, 2.0);
        let mut rt = Runtime::new(s, transcript_view, (468.0, 900.0), env);
        rt.frame(0.0);
        assert!(
            has_text(&rt, "prompt 9999: please summarize"),
            "tail row mounted"
        );
        assert!(
            !has_text(&rt, "prompt 0: please summarize"),
            "head row virtualized out"
        );
        assert!(rt.find("composer-send").is_some());
    }

    #[test]
    fn drill_open_uses_hint_or_parent_workspace() {
        let mut s = RuneTranscriptState::screenshot();
        s.workspace_id = "ws-harness".to_string();
        s.title = "Parent".to_string();
        open_subagent(&mut s, "child-1", "Worker", Some("ws-alpha"));
        let drill = s.active_subagent.as_ref().expect("drill open");
        assert_eq!(drill.child_id, "child-1");
        assert_eq!(drill.workspace_id, "ws-alpha");
        assert_eq!(drill.parent_title, "Parent");
        assert!(drill.loading);
        assert_eq!(s.drill_key.as_deref(), Some("ws-alpha:child-1"));
        // Empty hint falls back to the parent thread's workspace (the reference UI
        // `workspaceFallback`).
        open_subagent(&mut s, "child-2", "", None);
        assert_eq!(
            s.active_subagent
                .as_ref()
                .expect("drill reopen")
                .workspace_id,
            "ws-harness"
        );
        // Empty child id never opens.
        open_subagent(&mut s, "  ", "x", None);
        assert_eq!(
            s.active_subagent.as_ref().expect("drill kept").child_id,
            "child-2"
        );
        close_subagent(&mut s);
        assert!(s.active_subagent.is_none());
        assert!(s.drill_inbox.is_none());
        assert!(s.drill_key.is_none());
    }

    #[test]
    fn drill_poll_applies_child_history() {
        let mut s = RuneTranscriptState::screenshot();
        s.workspace_id = "ws-harness".to_string();
        open_subagent(&mut s, "child-1", "Worker", None);
        // Simulate the fetch thread delivering one user + one agent row.
        let rows = vec![
            ChatMsgRow {
                key: "c-u1".to_string(),
                role: "user".to_string(),
                body: "do it".to_string(),
                raw_body: "do it".to_string(),
                ..ChatMsgRow::default()
            },
            ChatMsgRow {
                key: "c-a1".to_string(),
                role: "agent".to_string(),
                body: "done".to_string(),
                raw_body: "done".to_string(),
                ..ChatMsgRow::default()
            },
        ];
        // Replace the real fetch with a deterministic send on the same channel.
        let (tx2, rx2) = std::sync::mpsc::channel();
        tx2.send(Ok(rows)).expect("send");
        s.drill_inbox = Some(rx2);
        assert!(poll_subagent(&mut s));
        let drill = s.active_subagent.as_ref().expect("drill kept");
        assert!(!drill.loading);
        assert!(drill.error.is_none());
        assert_eq!(drill.rows.len(), 2);
        assert_eq!(drill.rows[0].role, "user");
        assert_eq!(drill.rows[1].role, "agent");
        assert!(s.drill_inbox.is_none(), "fetch settled");
    }

    #[test]
    fn turn_projection_keeps_each_runs_tools_visible() {
        use crate::stream_accum::{LiveToolEvent, ToolStatus};
        let reasoning = |text: &str| StreamSegment::Reasoning {
            text: text.to_string(),
            agent: None,
            ms: Some(300),
        };
        let tool = |id: &str, name: &str, children: Vec<crate::stream_accum::ChildRef>| {
            StreamSegment::Tool {
                ev: Box::new(LiveToolEvent {
                    id: id.to_string(),
                    name: name.to_string(),
                    args: Some(r#"{"id":"x"}"#.to_string()),
                    status: ToolStatus::Completed,
                    ok: Some(true),
                    ms: Some(12),
                    preview: Some("ok".to_string()),
                    agent: None,
                    children,
                    child_session: None,
                    background_status: None,
                    metadata: None,
                }),
            }
        };
        let mut s = RuneTranscriptState::screenshot();
        s.live = false;
        s.rows = vec![
            RowData {
                key: "u".to_string(),
                role: "user",
                body: "call dev".to_string(),
                ..RowData::default()
            },
            RowData {
                key: "turn".to_string(),
                role: "agent",
                body: "final".to_string(),
                final_text: "final".to_string(),
                duration: "12s".to_string(),
                show_trace: true,
                trace_open: true,
                tool_open: std::collections::HashMap::from([("tools-status-1".to_string(), true)]),
                turn_runs: vec![
                    TurnRun {
                        activity: vec![
                            reasoning("dispatch"),
                            tool(
                                "delegate-1",
                                "delegate",
                                vec![crate::stream_accum::ChildRef {
                                    chat_id: "child-1".to_string(),
                                    label: Some("1+1".to_string()),
                                    agent_name: Some("Developer".to_string()),
                                    ..crate::stream_accum::ChildRef::default()
                                }],
                            ),
                            reasoning("wait"),
                            tool("status-1", "delegation_status", Vec::new()),
                            reasoning("check again"),
                            tool("status-2", "delegation_status", Vec::new()),
                        ],
                        final_text: "dispatched".to_string(),
                        ..TurnRun::default()
                    },
                    TurnRun {
                        activity: vec![reasoning("relay")],
                        final_text: "final".to_string(),
                        ..TurnRun::default()
                    },
                ],
                ..RowData::default()
            },
        ];
        // Canonical projection: bridge -> entries -> fold_with keeps every
        // run's tools (upstream grouping replaces Stark's trace accordion).
        let transcript = crate::transcript_bridge::build_transcript(&s);
        let detail = session_view::detail::Detail::default();
        let entries = session_view::timeline::entries(&transcript.messages, &detail);
        let blocks = session_view::turns::fold_with(&entries, false, &detail);
        let mut tool_ids: Vec<String> = Vec::new();
        let mut texts: Vec<String> = Vec::new();
        for block in &blocks {
            let steps: Vec<&session_view::turns::Step<'_>> = match block {
                session_view::turns::Block::Group { steps, .. }
                | session_view::turns::Block::Events { steps, .. }
                | session_view::turns::Block::Thought { steps, .. }
                | session_view::turns::Block::Calls { steps, .. } => steps.iter().collect(),
                session_view::turns::Block::Subagent { step, .. } => vec![step],
                session_view::turns::Block::Text { body, .. } => {
                    texts.push(body.with_str(|t| t.to_owned()));
                    Vec::new()
                }
                _ => Vec::new(),
            };
            for step in steps {
                if let Some(tool) = step.tool_ref() {
                    tool_ids.push(tool.id.to_string());
                }
            }
        }
        assert!(
            tool_ids.iter().any(|id| id == "delegate-1"),
            "subagent call survives: {tool_ids:?}"
        );
        assert!(
            tool_ids.iter().any(|id| id == "status-1"),
            "first delegation_status survives"
        );
        assert!(
            tool_ids.iter().any(|id| id == "status-2"),
            "second delegation_status survives"
        );
        assert!(
            texts.iter().any(|t| t.contains("dispatched")),
            "first run answer renders"
        );
        assert!(
            texts.iter().any(|t| t.contains("final")),
            "second run answer renders"
        );
    }

    #[test]
    fn tapping_delegation_card_opens_drill() {
        use crate::stream_accum::{ChildRef, LiveToolEvent, StreamSegment, ToolStatus};
        fn home_view(s: &RuneTranscriptState, _cx: &mut Cx<RuneTranscriptState>) -> El {
            // Shell composition: canonical main transcript with the drill
            // panel docked beside it in a row (guards the dual-scroll
            // layout composition the standalone pin used to panic on).
            let mut root = row().key("test-home").w_full().h_full().min_h(0.0);
            root = root.child(home_transcript_body::<RuneTranscriptState>(
                s,
                Thread::Main,
                468.0,
                720.0,
                false,
            ));
            if let Some(panel) =
                subagent_panel::<RuneTranscriptState>(s, s, Thread::Main, None, 420.0)
            {
                root = root.child(panel);
            }
            root
        }
        let mut s = RuneTranscriptState::screenshot();
        s.workspace_id = "ws-harness".to_string();
        s.title = "Parent".to_string();
        s.live = false;
        let delegation = StreamSegment::Tool {
            ev: Box::new(LiveToolEvent {
                id: "ev-1".to_string(),
                name: "delegate".to_string(),
                args: Some(r#"{"task":"help out"}"#.to_string()),
                status: ToolStatus::Completed,
                ok: Some(true),
                ms: None,
                preview: None,
                agent: None,
                children: vec![ChildRef {
                    chat_id: "child-9".to_string(),
                    job_id: None,
                    agent_name: Some("Worker".to_string()),
                    label: Some("help out".to_string()),
                    workspace_id: None,
                }],
                child_session: None,
                background_status: None,
                metadata: None,
            }),
        };
        s.rows = vec![RowData {
            key: "a1".to_string(),
            role: "agent",
            body: String::new(),
            raw_body: String::new(),
            is_streaming: true,
            activity: vec![delegation.clone()],
            timeline: vec![delegation],
            ..RowData::default()
        }];
        let env = Env::new(true, 2.0);
        let mut rt = Runtime::new(s, home_view, (468.0, 720.0), env);
        rt.frame(0.0);
        // Delegation card renders pressable with the Open affordance.
        let (cx, cy) = find_text(&rt, "help out").expect("subagent row placed");
        rt.pointer_down(cx, cy);
        rt.pointer_up(cx, cy);
        rt.frame(1.0 / 60.0);
        let drill = rt.state.active_subagent.as_ref().expect("drill opened");
        assert_eq!(drill.child_id, "child-9");
        assert_eq!(drill.workspace_id, "ws-harness", "hint falls back");
        rt.frame(1.0 / 60.0);
        assert!(
            rt.find("subagent-panel-surface").is_some(),
            "drill panel mounted"
        );
        assert!(
            rt.find("subagent-status-bar").is_some(),
            "subagent status strip mounted above the composer"
        );
    }

    #[test]
    fn drill_view_shows_header_body_and_back() {
        let mut s = RuneTranscriptState::screenshot();
        s.workspace_id = "ws-harness".to_string();
        s.title = "Parent".to_string();
        open_subagent(&mut s, "child-1", "Worker", None);
        // Deterministic rows (no network in the view test).
        s.drill_inbox = None;
        s.active_subagent.as_mut().expect("drill").loading = false;
        s.active_subagent.as_mut().expect("drill").rows = vec![RowData {
            key: "c-a1".to_string(),
            role: "agent",
            body: "hello from child".to_string(),
            raw_body: "hello from child".to_string(),
            ..RowData::default()
        }];
        let env = Env::new(true, 2.0);
        let mut rt = Runtime::new(s, transcript_view, (468.0, 720.0), env);
        rt.frame(0.0);
        assert!(rt.find("subagent-panel").is_some(), "drill mounted");
        assert!(rt.find("subagent-panel-surface").is_some(), "panel surface");
        assert!(
            rt.find("subagent-panel-close").is_some(),
            "panel close button"
        );
        assert!(
            rt.find("subagent-view-parent").is_some(),
            "breadcrumb parent"
        );
        assert!(rt.find("subagent-view-child").is_some(), "breadcrumb child");
        assert!(
            rt.find("subagent-view-nodock").is_some(),
            "no child thread to message"
        );
        // Close dismisses the docked panel.
        let (bx, by) = rt.find("subagent-panel-close").expect("close placed");
        rt.pointer_down(bx, by);
        rt.pointer_up(bx, by);
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state.active_subagent.is_none(),
            "close dismisses the drill"
        );
    }

    fn overlay_view(s: &RuneTranscriptState, _cx: &mut rune::Cx<RuneTranscriptState>) -> El {
        if s.voice.live || s.voice.note.is_some() {
            voice_overlay::<RuneTranscriptState>(s, Thread::Main)
        } else {
            rune::el().key("voice-overlay-gone")
        }
    }

    #[test]
    fn native_voice_has_no_in_app_modal() {
        let mut s = RuneTranscriptState::screenshot();
        s.voice.live = true;
        s.voice.level = 0.6;
        let env = Env::new(true, 2.0);
        let mut rt = Runtime::new(s, transcript_view, (468.0, 720.0), env);
        rt.frame(0.0);
        assert!(
            rt.find("voice-overlay").is_none(),
            "native live voice belongs to the Stark Island"
        );
    }

    #[test]
    fn browser_voice_overlay_stops_capture() {
        let mut s = RuneTranscriptState::screenshot();
        s.voice.live = true;
        s.voice.level = 0.6;
        let env = Env::new(true, 2.0);
        let mut rt = Runtime::new(s, overlay_view, (468.0, 720.0), env);
        rt.frame(0.0);
        assert!(rt.find("voice-overlay").is_some(), "overlay mounted");
        assert!(rt.find("voice-bars").is_some(), "meter renders");
        assert!(rt.find("voice-stop").is_some(), "stop placed");
        let (x, y) = rt.find("voice-stop").expect("stop placed");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        assert!(!rt.state.voice.live, "stop ends capture");
        assert!(rt.find("voice-overlay").is_none(), "overlay leaves");
    }

    #[test]
    fn browser_voice_note_overlay_closes_and_clears() {
        let mut s = RuneTranscriptState::screenshot();
        s.voice.note = Some("no microphone found".to_string());
        let env = Env::new(true, 2.0);
        let mut rt = Runtime::new(s, overlay_view, (468.0, 720.0), env);
        rt.frame(0.0);
        assert!(rt.find("voice-overlay").is_some(), "note surfaces");
        assert!(rt.find("voice-text").is_some(), "note copy placed");
        let (x, y) = rt.find("voice-stop").expect("close placed");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.state.voice.note.is_none(), "close clears note");
        assert!(rt.find("voice-overlay").is_none(), "overlay leaves");
    }

    #[test]
    fn voice_live_bubble_shows_in_home_view() {
        let mut s = RuneTranscriptState::screenshot();
        s.rows.clear();
        s.voice.live = true;
        s.voice.live_text = "hello world".to_string();
        let env = Env::new(true, 2.0);
        let mut rt = Runtime::new(s, home_attachments_view, (468.0, 720.0), env);
        rt.frame(0.0);
        // Interim words render as the trailing bubble (bridged as the
        // `voice-live-input` user message; canonical owns the bubble).
        assert!(has_text(&rt, "hello world"), "bubble placed");
        assert!(
            rt.find("transcript-empty").is_none(),
            "bubble counts as content"
        );
    }

    #[test]
    fn voice_final_stages_composer_draft() {
        use crate::voice::VoiceMsg;
        let mut s = RuneTranscriptState::screenshot();
        s.voice.live = true;
        let (tx, rx) = std::sync::mpsc::channel();
        s.voice.rx = Some(rx);
        tx.send(VoiceMsg::Transcript {
            text: "remind me at five".to_string(),
            is_final: true,
        })
        .expect("send final");
        let mut run_tx = rune::Tx::default();
        assert!(drain_run_inbox(&mut s, 0.0, &mut run_tx));
        // Canonical prompt lands in the draft; the bubble is gone.
        assert_eq!(s.edit.text, "remind me at five");
        assert!(s.voice.live_text.is_empty());
        assert!(!s.voice.live);
    }

    #[test]
    fn settings_matches_reference_sections() {
        let mut s = RuneTranscriptState::screenshot();
        s.settings.open = true;
        let env = Env::new(true, 2.0);
        let mut rt = Runtime::new(s, transcript_view, (468.0, 720.0), env);
        rt.frame(0.0);
        for key in [
            "settings-card",
            "settings-backdrop",
            "settings-title",
            "settings-close",
            "settings-section-live",
            "settings-island-toggle",
            "settings-auto-send",
            "settings-capture-exclusion",
            "settings-section-updates",
            "settings-section-backup",
            "settings-section-migration",
            "settings-backup-file",
            "settings-backup-root",
            "settings-import-folder",
        ] {
            assert!(rt.find(key).is_some(), "{key} mounted");
        }
        // Windows-only row: other platforms do not mount it.
        #[cfg(windows)]
        assert!(
            rt.find("settings-start-with-windows").is_some(),
            "settings-start-with-windows mounted"
        );
        for stale in [
            "settings-row-model",
            "settings-row-mic",
            "settings-row-theme",
            "settings-row-backend",
        ] {
            assert!(rt.find(stale).is_none(), "{stale} is the old placeholder");
        }
    }

    #[test]
    fn canonical_inbox_mirrors_queue_items() {
        let mut s = RuneTranscriptState::empty_home();
        s.queue.items = vec![
            crate::session_history::QueueItem {
                kind: "steering".to_string(),
                text: "go on".to_string(),
                id: "msg-queue-1".to_string(),
                delivery: "steer".to_string(),
            },
            crate::session_history::QueueItem {
                kind: "follow_up".to_string(),
                text: "later".to_string(),
                id: "msg-queue-2".to_string(),
                delivery: "queue".to_string(),
            },
        ];
        sync_canonical_inbox(&mut s);
        let inbox = s.canonical_inbox.as_ref().expect("inbox synced");
        assert_eq!(inbox.items.len(), 2);
        assert_eq!(inbox.items[0].id, "msg-queue-1");
        assert_eq!(inbox.items[0].text, "go on");
        assert_eq!(
            inbox.items[0].delivery,
            opencode_kit::model::Delivery::Steer
        );
        assert_eq!(
            inbox.items[1].delivery,
            opencode_kit::model::Delivery::Queue
        );
        // Unchanged queue: sync is a no-op (same rebuilt inbox retained).
        let before = s.canonical_inbox.as_ref().map(|i| i.revision());
        sync_canonical_inbox(&mut s);
        assert_eq!(s.canonical_inbox.as_ref().map(|i| i.revision()), before);
    }

    #[test]
    fn error_row_retry_replays_last_prompt() {
        use super::*;
        use rune::{Env, Runtime};
        let mut init = RuneTranscriptState::screenshot();
        init.live = false;
        init.api_port = 1; // closed port: staging never reaches a server
        init.rows = vec![
            RowData {
                key: "u1".to_string(),
                role: "user",
                body: "do it".to_string(),
                at: "2026-11-24T10:00:00Z".to_string(),
                ..RowData::default()
            },
            RowData {
                key: "e1".to_string(),
                role: "error",
                body: "boom".to_string(),
                at: "2026-11-24T10:00:01Z".to_string(),
                ..RowData::default()
            },
        ];
        fn home_view(s: &RuneTranscriptState, _cx: &mut Cx<RuneTranscriptState>) -> El {
            home_transcript_body::<RuneTranscriptState>(s, Thread::Main, 468.0, 720.0, false)
        }
        let mut rt = Runtime::new(init, home_view, (468.0, 720.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();
        rt.frame(0.0);
        let (x, y) = rt
            .find("e1-retry")
            .expect("retry button in the turn footer");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(
            rt.state
                .rows
                .iter()
                .rev()
                .any(|r| r.role == "user" && r.body == "do it" && r.key != "u1"),
            "retry replays the last prompt as a new user row: {:?}",
            rt.state
                .rows
                .iter()
                .map(|r| (r.key.as_str(), r.role))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn permission_panel_replaces_dock_and_allow_clears() {
        use super::*;
        use rune::{Env, Runtime};
        let mut init = RuneTranscriptState::screenshot();
        init.live = false;
        init.api_port = 1; // closed port: the reply POST never lands
        init.permission_pending = vec![opencode_kit::model::parse_permission(&serde_json::json!({
            "id": "perm-1",
            "sessionID": init.chat_id.clone(),
            "action": "edit",
            "resources": ["src/main.rs"],
            "message": "Allow editing this file?",
            "save": ["src/**"],
        }))
        .expect("canonical permission parse")];
        fn home_view(s: &RuneTranscriptState, _cx: &mut Cx<RuneTranscriptState>) -> El {
            home_transcript_body::<RuneTranscriptState>(s, Thread::Main, 468.0, 720.0, false)
        }
        let mut rt = Runtime::new(init, home_view, (468.0, 720.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(
            rt.find("permission-card").is_some(),
            "canonical permission dock owns the dock"
        );
        assert!(rt.find("perm-once").is_some(), "allow once mounted");
        assert!(
            rt.find("perm-always").is_some(),
            "always mounted when saveable"
        );
        assert!(rt.find("perm-deny").is_some(), "deny mounted");
        assert!(
            rt.find("composer-input").is_none(),
            "composer not built while the ask is pending"
        );
        let (x, y) = rt.find("perm-once").expect("allow placed");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(
            rt.state.permission_pending.is_empty(),
            "allow clears the ask optimistically"
        );
    }

    #[test]
    fn ask_dock_replaces_composer_with_canonical_face() {
        use rune::{Env, Runtime};
        let mut init = RuneTranscriptState::screenshot();
        init.live = false;
        init.chat_id = "chat-a".to_string();
        let batches = crate::ask::AskBatch::list_from_json(&serde_json::json!({
            "batches": [{
                "batch_id": "b1",
                "chat_id": "chat-a",
                "created": 42,
                "questions": [{
                    "id": "q1",
                    "question": "Which branch?",
                    "options": ["main", "dev"],
                }]
            }]
        }));
        init.ask.adopt(batches);
        assert!(init.ask.bind_visible("chat-a"));
        fn home_view(s: &RuneTranscriptState, _cx: &mut Cx<RuneTranscriptState>) -> El {
            home_transcript_body::<RuneTranscriptState>(s, Thread::Main, 468.0, 720.0, false)
        }
        let mut rt = Runtime::new(init, home_view, (468.0, 720.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(
            rt.find("composer-input").is_none(),
            "composer not built while a question is pending"
        );
        assert!(
            rt.find("q-opt-0").is_some() || rt.find("q-options-0").is_some(),
            "canonical question face mounted (option rows present)"
        );
    }

    #[test]
    fn todo_pill_shows_plan_over_composer() {
        use crate::stream_accum::{LiveToolEvent, StreamSegment, ToolStatus};
        use rune::{Env, Runtime};
        let mut init = RuneTranscriptState::screenshot();
        init.live = true;
        init.chat_id = "chat-a".to_string();
        init.rows.push(RowData {
            key: "todo-row".to_string(),
            role: "assistant",
            timeline: vec![StreamSegment::Tool {
                ev: Box::new(LiveToolEvent {
                    id: "todo-call".to_string(),
                    name: "todowrite".to_string(),
                    args: Some(
                        r#"{"todos":[{"content":"Wire the thing","status":"in_progress","priority":"high"},{"content":"Ship it","status":"pending","priority":"low"}]}"#
                            .to_string(),
                    ),
                    status: ToolStatus::Completed,
                    ok: Some(true),
                    ms: Some(5),
                    preview: None,
                    agent: None,
                    children: Vec::new(),
                    child_session: None,
                    background_status: None,
                    metadata: None,
                }),
            }],
            ..RowData::default()
        });
        init.sync_find_transcript();
        let shown = opencode_feature_timeline_extras::todos::shown_todos(&init, "chat-a");
        assert_eq!(
            shown.len(),
            2,
            "plan read from the todowrite call: {shown:?}"
        );
        assert_eq!(shown[0].content, "Wire the thing");
        fn home_view(s: &RuneTranscriptState, _cx: &mut Cx<RuneTranscriptState>) -> El {
            home_transcript_body::<RuneTranscriptState>(s, Thread::Main, 468.0, 720.0, false)
        }
        let mut rt = Runtime::new(init, home_view, (468.0, 720.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(
            rt.find("todo-pill-chat-a").is_some(),
            "canonical todo pill mounted over the composer while running"
        );
        assert!(
            rt.find("composer-input").is_some(),
            "composer still mounted under the pill"
        );
    }

    fn artifact_row(key: &str, run_id: &str) -> RowData {
        use crate::chats::{ArtifactFile, ArtifactStatus, RunArtifacts};
        let mut files = Vec::new();
        for (i, (path, status)) in [
            ("src/main.rs", ArtifactStatus::Modified),
            ("new.txt", ArtifactStatus::Added),
            ("old.txt", ArtifactStatus::Deleted),
            ("docs.md", ArtifactStatus::Modified),
        ]
        .into_iter()
        .enumerate()
        {
            files.push(ArtifactFile {
                path: path.to_string(),
                status,
                additions: (i as u64) + 1,
                deletions: i as u64,
                diff: format!("@@ -1 +1 @@\n-{path}\n+{path}\n"),
            });
        }
        RowData {
            key: key.to_string(),
            role: "agent",
            body: "edited files".to_string(),
            raw_body: "edited files".to_string(),
            final_text: "edited files".to_string(),
            artifacts: Some(RunArtifacts {
                run_id: run_id.to_string(),
                files,
                total_additions: Some(10),
                total_deletions: Some(6),
                tests_passing: true,
            }),
            ..RowData::default()
        }
    }

    #[test]
    fn artifact_panel_renders_counts_and_expands() {
        let mut s = RuneTranscriptState::screenshot();
        s.rows = vec![artifact_row("a1", "run-7")];
        let env = Env::new(true, 2.0);
        let mut rt = Runtime::new(s, home_attachments_view, (468.0, 720.0), env);
        rt.frame(0.0);
        // Header card with undo + review actions renders.
        assert!(rt.find("a1-artifacts").is_some(), "panel placed");
        assert!(rt.find("a1-artifact-undo").is_some(), "undo placed");
        assert!(rt.find("a1-artifact-review").is_some(), "review placed");
        // First three files visible, the fourth behind the expander.
        assert!(rt.find("a1-artifact-file-0").is_some());
        assert!(rt.find("a1-artifact-file-2").is_some());
        assert!(rt.find("a1-artifact-file-3").is_none(), "paged");
        assert!(rt.find("a1-artifact-more").is_some(), "expander placed");
        let (x, y) = rt.find("a1-artifact-more").expect("expander placed");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("a1-artifact-file-3").is_some(), "expands");
        // Second press collapses back (conditional content, no animation).
        let (x, y) = rt.find("a1-artifact-more").expect("expander placed");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("a1-artifact-file-3").is_none(), "collapses");
    }

    #[test]
    fn artifact_review_opens_modal_with_diffs_and_closes() {
        let mut s = RuneTranscriptState::screenshot();
        s.rows = vec![artifact_row("a1", "run-7")];
        let env = Env::new(true, 2.0);
        let mut rt = Runtime::new(s, home_attachments_view, (468.0, 720.0), env);
        rt.frame(0.0);
        let (x, y) = rt.find("a1-artifact-review").expect("review placed");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert!(
            rt.find("artifact-review-overlay").is_some(),
            "modal mounted"
        );
        assert!(rt.find("artifact-review-title").is_some(), "title placed");
        assert!(rt.find("artifact-review-close").is_some(), "close placed");
        let (x, y) = rt.find("artifact-review-close").expect("close placed");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.artifact_review.is_none(), "modal dismissed");
        assert!(rt.find("artifact-review-overlay").is_none(), "layer leaves");
    }

    #[test]
    fn artifact_undo_disabled_without_run_id() {
        let mut s = RuneTranscriptState::screenshot();
        s.rows = vec![artifact_row("a1", "")];
        let env = Env::new(true, 2.0);
        let mut rt = Runtime::new(s, home_attachments_view, (468.0, 720.0), env);
        rt.frame(0.0);
        // Pill renders but carries no press (the reference UI `disabled`).
        assert!(rt.find("a1-artifact-undo").is_some(), "pill placed");
        let (x, y) = rt.find("a1-artifact-undo").expect("pill placed");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state.artifact_undo.is_empty(),
            "disabled pill never fires"
        );
    }

    #[test]
    fn artifact_undo_poll_applies_status() {
        use crate::rune_transcript::ArtifactUndo;
        let mut s = RuneTranscriptState::screenshot();
        s.artifact_undo
            .insert("a1".to_string(), ArtifactUndo::Working);
        let (tx, rx) = std::sync::mpsc::channel();
        s.artifact_undo_inbox = Some(rx);
        tx.send(("a1".to_string(), Ok("undone".to_string())))
            .expect("send");
        assert!(poll_artifact_undo(&mut s));
        assert_eq!(s.artifact_undo["a1"], ArtifactUndo::Undone);
        // Conflict stays visible; transport errors re-arm the pill.
        let (tx, rx) = std::sync::mpsc::channel();
        s.artifact_undo_inbox = Some(rx);
        tx.send(("a1".to_string(), Ok("conflict".to_string())))
            .expect("send");
        assert!(poll_artifact_undo(&mut s));
        assert_eq!(s.artifact_undo["a1"], ArtifactUndo::Conflict);
        let (tx, rx) = std::sync::mpsc::channel();
        s.artifact_undo_inbox = Some(rx);
        tx.send(("a1".to_string(), Err("down".to_string())))
            .expect("send");
        assert!(poll_artifact_undo(&mut s));
        assert_eq!(s.artifact_undo["a1"], ArtifactUndo::Failed);
        assert!(s.artifact_undo_inbox.is_none(), "fetch settled");
    }

    #[test]
    fn artifact_undo_press_starts_working() {
        let mut s = RuneTranscriptState::screenshot();
        s.rows = vec![artifact_row("a1", "run-7")];
        let env = Env::new(true, 2.0);
        let mut rt = Runtime::new(s, home_attachments_view, (468.0, 720.0), env);
        rt.frame(0.0);
        let (x, y) = rt.find("a1-artifact-undo").expect("undo placed");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        // The pill arms immediately; the localhost POST resolves on poll
        // (failed or not, state leaves Working exactly once).
        assert_eq!(
            rt.state.artifact_undo.get("a1"),
            Some(&crate::rune_transcript::ArtifactUndo::Working)
        );
    }

    #[test]
    fn task_list_renders_nested_checkboxes() {
        let body = "- [x] Freeze the numbers\n- [ ] Re-run the capture\n  - [ ] Nested follow-up\n";
        let mut s = RuneTranscriptState::screenshot();
        s.rows = vec![RowData {
            key: "t1".to_string(),
            role: "agent",
            body: body.to_string(),
            raw_body: body.to_string(),
            final_text: body.to_string(),
            ..RowData::default()
        }];
        let env = Env::new(true, 2.0);
        let mut rt = Runtime::new(s, home_attachments_view, (468.0, 720.0), env);
        rt.frame(0.0);
        rt.settle_all();
        rt.frame(0.0);
        // Top-level items plus the nested leaf all lay out (canonical
        // markdown owns the task-list rendering now).
        assert!(has_text(&rt, "Freeze the numbers"), "checked item renders");
        assert!(has_text(&rt, "Re-run the capture"), "open item renders");
        assert!(has_text(&rt, "Nested follow-up"), "nested item renders");
    }

    #[test]
    fn table_renders_measured_wrap_with_header_and_rows() {
        let body =
            "| Surface | Delta |\n| --- | ---: |\n| **Paragraph** | 0.000 |\n| `Code` | 0.000 |\n";
        let mut s = RuneTranscriptState::screenshot();
        s.rows = vec![RowData {
            key: "t1".to_string(),
            role: "agent",
            body: body.to_string(),
            raw_body: body.to_string(),
            final_text: body.to_string(),
            ..RowData::default()
        }];
        let env = Env::new(true, 2.0);
        let mut rt = Runtime::new(s, home_attachments_view, (468.0, 720.0), env);
        rt.frame(0.0);
        // Header and both rows render through canonical markdown.
        assert!(has_text(&rt, "Surface"), "header renders");
        assert!(has_text(&rt, "Paragraph"), "first row renders");
        assert!(has_text(&rt, "0.000"), "values render");
    }

    #[test]
    fn row_key_fingerprint_detects_reorder_and_same_count_replacement() {
        let row = |key: &str| RowData {
            key: key.to_string(),
            ..RowData::default()
        };
        let ab = [row("a"), row("b")];
        let ba = [row("b"), row("a")];
        let ac = [row("a"), row("c")];
        assert_ne!(row_keys_fingerprint(&ab), row_keys_fingerprint(&ba));
        assert_ne!(row_keys_fingerprint(&ab), row_keys_fingerprint(&ac));
        assert_eq!(row_keys_fingerprint(&ab), row_keys_fingerprint(&ab));
    }

    #[test]
    fn entrance_only_for_a_key_the_list_has_not_shown() {
        use std::collections::HashSet;
        let user = RowData {
            key: "u".to_string(),
            role: "user",
            ..RowData::default()
        };
        let agent = RowData {
            key: "a".to_string(),
            role: "agent",
            ..RowData::default()
        };
        let system = RowData {
            key: "s".to_string(),
            role: "system",
            event: "aborted".to_string(),
            ..RowData::default()
        };
        let agent_event = RowData {
            key: "ae".to_string(),
            role: "agent",
            event: "aborted".to_string(),
            ..RowData::default()
        };
        let mut seen = HashSet::new();
        let user_enter = row_entrance(&user, &seen).expect("new user row animates");
        assert_eq!(user_enter.insertion.offset.x, 14.0);
        assert_eq!(row_entrance(&agent, &seen).unwrap().insertion.offset.y, 8.0);
        assert_eq!(
            row_entrance(&system, &seen).unwrap().insertion.offset.y,
            2.0,
            "system rows use the generic fade"
        );
        assert_eq!(
            row_entrance(&agent_event, &seen)
                .unwrap()
                .insertion
                .offset
                .y,
            8.0,
            "MessageBubble keys the entrance off the role, not the event kind"
        );
        seen.insert("u".to_string());
        assert!(
            row_entrance(&user, &seen).is_none(),
            "a virtual remount must not replay the entrance"
        );
    }

    #[test]
    fn history_reload_marks_every_landed_row_seen() {
        let mut s = RuneTranscriptState::screenshot();
        let keys: Vec<String> = s.rows.iter().map(|row| row.key.clone()).collect();
        // The same call `apply_chat_messages` makes after replacing rows.
        s.mark_history_seen();
        for key in &keys {
            assert!(s.seen_rows.contains(key), "{key} landed as history");
        }
        assert!(
            row_entrance(&s.rows[0], &s.seen_rows).is_none(),
            "history appears as it is, not with a mount entrance"
        );
    }

    fn home_test_view(s: &RuneTranscriptState, _: &mut rune::Cx<RuneTranscriptState>) -> El {
        home_transcript_body::<RuneTranscriptState>(s, Thread::Main, 468.0, 720.0, false)
    }

    #[test]
    fn live_reasoning_and_tool_rows_carry_their_own_labels() {
        let env = Env::new(true, 1.0);
        let mut s = RuneTranscriptState::stream_demo();
        s.mark_history_seen();
        // Canonical model first: the live row carries its reasoning part
        // and the grep tool part, in order. (In the Compact detail the
        // folded group trigger carries the activity label; the thought
        // heading itself only shows once the group opens upstream.)
        let transcript = crate::transcript_bridge::build_transcript(&s);
        let assistant = transcript
            .messages
            .iter()
            .find_map(|m| match m {
                opencode_kit::model::Message::Assistant(a) => Some(a),
                _ => None,
            })
            .expect("live assistant step");
        assert!(
            assistant
                .parts
                .iter()
                .any(|p| matches!(p, opencode_kit::model::Part::Reasoning { .. })),
            "reasoning part present"
        );
        assert!(
            assistant.parts.iter().any(|p| matches!(
                p,
                opencode_kit::model::Part::Tool(t) if t.name.as_str() == "grep"
            )),
            "grep tool part present"
        );
        let mut rt = Runtime::new(s, home_test_view, (468.0, 720.0), env);
        rt.frame(0.0);
        for _ in 0..6 {
            rt.frame(1.0 / 60.0);
        }
        rt.settle_all();
        rt.frame(0.0);
        assert!(has_text(&rt, "Playing"), "live answer text renders");
    }

    fn ask_test_view(s: &RuneTranscriptState, _: &mut rune::Cx<RuneTranscriptState>) -> El {
        let batch = s.ask.batches.first().expect("ask demo batch").clone();
        crate::ask::ask_panel::<RuneTranscriptState>(&batch, &s.ask, Thread::Main, false, 720.0)
    }

    #[test]
    fn ask_option_wrapper_keeps_the_button_box() {
        let env = Env::new(true, 1.0);
        let mut rt = Runtime::new(ask_demo(), ask_test_view, (468.0, 720.0), env);
        rt.frame(0.0);
        let outer = rt
            .presented("ask-option-scope-0")
            .expect("option wrapper")
            .0;
        let inner = rt
            .presented("ask-option-scope-0-button")
            .expect("option button")
            .0;
        for (index, (a, b)) in outer.iter().zip(inner.iter()).enumerate() {
            assert!(
                (a - b).abs() < 0.51,
                "wrapper inset at lane {index}: outer {outer:?}, inner {inner:?}"
            );
        }
        assert!(rt.find("ask-option-scope-1").is_some());
    }

    /// Minimal one-request-at-a-time HTTP server for run-client tests. Not
    /// chunked: the SSE reader supports close-delimited bodies too.
    struct MockServer {
        port: u16,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockServer {
        fn start(
            handler: impl Fn(&str, &str, &str) -> (u16, String) + Send + Sync + 'static,
        ) -> Self {
            use std::io::{BufRead, BufReader, Read, Write};
            use std::sync::atomic::Ordering;

            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let handler = std::sync::Arc::new(handler);
            let thread_stop = stop.clone();
            let thread_requests = requests.clone();
            // Thread-per-connection, like the real server: a single-threaded
            // accept loop starved the driver threads under parallel test load
            // (each connection waited for every earlier one), which surfaced
            // as spurious `error` frames. Accept stays non-blocking + polling
            // so Drop can stop it; workers are detached (responses are
            // immediate, so nothing outlives the test by more than a flush).
            let handle = std::thread::spawn(move || {
                while !thread_stop.load(Ordering::Relaxed) {
                    let (mut sock, _) = match listener.accept() {
                        Ok(value) => value,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                            continue;
                        }
                        Err(_) => break,
                    };
                    let handler = handler.clone();
                    let thread_requests = thread_requests.clone();
                    std::thread::spawn(move || {
                        let mut reader = BufReader::new(sock.try_clone().unwrap());
                        let mut request_line = String::new();
                        if reader.read_line(&mut request_line).is_err() {
                            return;
                        }
                        let method = request_line
                            .split_whitespace()
                            .next()
                            .unwrap_or_default()
                            .to_string();
                        let path = request_line
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or_default()
                            .to_string();
                        let mut content_len = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).is_err() {
                                break;
                            }
                            let line = line.trim();
                            if line.is_empty() {
                                break;
                            }
                            if let Some(value) = line.strip_prefix("Content-Length:") {
                                content_len = value.trim().parse().unwrap_or(0);
                            }
                        }
                        let mut body = vec![0u8; content_len];
                        let _ = reader.read_exact(&mut body);
                        thread_requests
                            .lock()
                            .unwrap()
                            .push(format!("{method} {path}"));
                        let (status, response_body) =
                            handler(&method, &path, &String::from_utf8_lossy(&body));
                        let reason = match status {
                            200 => "OK",
                            202 => "Accepted",
                            409 => "Conflict",
                            _ => "Error",
                        };
                        let head = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            response_body.len()
                        );
                        let _ = sock.write_all(head.as_bytes());
                        let _ = sock.write_all(response_body.as_bytes());
                    });
                }
            });
            Self {
                port,
                stop,
                requests,
                handle: Some(handle),
            }
        }

        fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn run_request(prompt: &str) -> crate::stream::RunRequest {
        crate::stream::RunRequest {
            prompt: prompt.to_string(),
            model: "m".to_string(),
            temperature: 0.7,
            workspace_path: String::new(),
            workspace_id: "ws-harness".to_string(),
            attachments: Vec::new(),
            command_id: crate::stream::next_command_id(),
            id: crate::stream::next_message_id(),
            delivery: "steer".to_string(),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn dropped_feed_recovers_from_log_then_resumes_live() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let events = std::sync::Arc::new(AtomicUsize::new(0));
        let handler_events = events.clone();
        let server = MockServer::start(move |method, path, _body| {
            match (method, path) {
            ("POST", "/api/chats/c1/run") => (
                202,
                r#"{"accepted":true,"chat_id":"c1","run_id":"run-1","after_seq":5}"#
                    .to_string(),
            ),
            ("GET", "/api/chats/c1/events") => {
                let count = handler_events.fetch_add(1, Ordering::SeqCst);
                if count == 0 {
                    (
                        200,
                        "data: {\"type\":\"server.connected\",\"data\":{\"chat_id\":\"c1\",\"running\":false,\"seq\":5}}\n\n".to_string(),
                    )
                } else {
                    (
                        200,
                        concat!(
                            "data: {\"type\":\"server.connected\",\"data\":{\"chat_id\":\"c1\",\"running\":true,\"seq\":6}}\n\n",
                            "data: {\"type\":\"done\",\"data\":{\"status\":\"complete\"}}\n\n"
                        )
                        .to_string(),
                    )
                }
            }
            ("GET", p) if p.starts_with("/api/runs/active") => {
                (200, r#"{"running":true,"chat_id":"c1"}"#.to_string())
            }
            ("GET", p) if p.starts_with("/api/state") => (
                200,
                r#"{"active_node":"agent","outputs":{},"token_usage":{}}"#.to_string(),
            ),
            ("GET", p) if p.starts_with("/api/chats/c1/log") => (
                200,
                concat!(
                    "data: {\"type\":\"delta\",\"durable\":{\"aggregateID\":\"c1\",\"seq\":6,\"version\":1},\"data\":{\"kind\":\"text\",\"role\":\"assistant\",\"text\":\"recovered\"}}\n\n",
                    "data: {\"type\":\"log.synced\",\"aggregateID\":\"c1\",\"seq\":6}\n\n"
                )
                .to_string(),
            ),
            _ => (404, "{}".to_string()),
        }
        });

        let (tx, rx) = std::sync::mpsc::channel();
        drive_chat_run_native("127.0.0.1", server.port, "c1", run_request("hello"), tx);
        let frames: Vec<_> = rx.try_iter().collect();
        // Machine-ordered recovery: the durable snapshot applies directly onto
        // the live row — no `reset` wipe first, so a reconnect never flashes
        // the turn away. A duplicate live copy would be dropped by the
        // machine's cursor instead of rendered twice.
        assert!(
            !frames
                .iter()
                .any(|frame| frame.event == "delta"
                    && frame.data["kind"] == serde_json::json!("reset")),
            "recovery must not wipe the live row: {frames:?}"
        );
        assert!(
            frames.iter().any(|frame| frame.event == "delta"
                && frame.data["kind"] == serde_json::json!("text_snapshot")
                && frame.data["text"] == serde_json::json!("recovered")),
            "{frames:?}"
        );
        assert_eq!(frames.last().unwrap().event, "done");
        assert!(!frames.iter().any(|frame| frame.event == "error"));
        let requests = server.requests();
        assert!(
            requests
                .iter()
                .any(|line| line == "GET /api/chats/c1/log?after=5&follow=1"),
            "{requests:?}"
        );
        assert_eq!(
            requests
                .iter()
                .filter(|line| *line == "GET /api/chats/c1/events")
                .count(),
            2,
            "{requests:?}"
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn dropped_feed_finishes_only_after_active_and_state_confirm_it() {
        let server = MockServer::start(move |method, path, _body| {
            match (method, path) {
            ("POST", "/api/chats/c1/run") => (
                202,
                r#"{"accepted":true,"chat_id":"c1","run_id":"run-1","after_seq":3}"#
                    .to_string(),
            ),
            ("GET", "/api/chats/c1/events") => (
                200,
                "data: {\"type\":\"server.connected\",\"data\":{\"chat_id\":\"c1\",\"running\":false,\"seq\":3}}\n\n"
                    .to_string(),
            ),
            ("GET", p) if p.starts_with("/api/runs/active") => {
                (200, r#"{"running":false,"chat_id":"c1"}"#.to_string())
            }
            ("GET", p) if p.starts_with("/api/state") => {
                (200, r#"{"active_node":"done","outputs":{}}"#.to_string())
            }
            _ => (404, "{}".to_string()),
        }
        });

        let (tx, rx) = std::sync::mpsc::channel();
        drive_chat_run_native("127.0.0.1", server.port, "c1", run_request("hello"), tx);
        let frames: Vec<_> = rx.try_iter().collect();
        assert!(
            frames.iter().any(|frame| frame.event == "state"
                && frame.data["active_node"] == serde_json::json!("done")),
            "{frames:?}"
        );
        assert_eq!(frames.last().unwrap().event, "done");
        assert_eq!(
            frames.last().unwrap().data["status"],
            serde_json::json!("complete")
        );
        assert!(
            !frames
                .iter()
                .any(|frame| frame.event == "delta"
                    && frame.data["kind"] == serde_json::json!("reset")),
            "no replay when the server confirms the run is inactive: {frames:?}"
        );
        assert!(!server
            .requests()
            .iter()
            .any(|line| line.starts_with("GET /api/chats/c1/log")));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn run_command_conflict_steers_instead_of_dropping_the_prompt() {
        let server = MockServer::start(move |method, path, body| {
            match (method, path) {
            ("POST", "/api/chats/c1/run") => (
                409,
                r#"{"error":"This chat already has a running agent.","code":"already_running","chat_id":"c1","run_id":"run-live","current_seq":9}"#
                    .to_string(),
            ),
            ("POST", "/api/steer") => {
                assert!(body.contains("\"message\":\"hello\""), "{body}");
                (200, r#"{"ok":true}"#.to_string())
            }
            ("GET", "/api/chats/c1/events") => (
                200,
                concat!(
                    "data: {\"type\":\"server.connected\",\"data\":{\"chat_id\":\"c1\",\"running\":true,\"seq\":9}}\n\n",
                    "data: {\"type\":\"done\",\"data\":{\"status\":\"complete\"}}\n\n"
                )
                .to_string(),
            ),
            ("GET", p) if p.starts_with("/api/state") => {
                (200, r#"{"active_node":"agent","outputs":{}}"#.to_string())
            }
            // A steered-onto live run still does the handshake catch-up; the
            // production log always answers (here: nothing new, just synced).
            ("GET", p) if p.starts_with("/api/chats/c1/log") => (
                200,
                "data: {\"type\":\"log.synced\",\"aggregateID\":\"c1\",\"seq\":9}\n\n".to_string(),
            ),
            _ => (404, "{}".to_string()),
        }
        });

        let (tx, rx) = std::sync::mpsc::channel();
        drive_chat_run_native("127.0.0.1", server.port, "c1", run_request("hello"), tx);
        let frames: Vec<_> = rx.try_iter().collect();
        assert_eq!(frames.last().unwrap().event, "done");
        assert!(!frames.iter().any(|frame| frame.event == "error"));
        let requests = server.requests();
        assert!(
            requests.iter().any(|line| line == "POST /api/steer"),
            "{requests:?}"
        );
        assert_eq!(
            requests
                .iter()
                .filter(|line| *line == "POST /api/chats/c1/run")
                .count(),
            1,
            "a conflict must never start a second run: {requests:?}"
        );
    }

    #[test]
    fn a_dead_run_channel_never_finalizes_as_success() {
        let mut s = RuneTranscriptState::screenshot();
        s.rows.push(RowData {
            key: crate::stream::LIVE_ROW_KEY.to_string(),
            role: "agent",
            is_streaming: true,
            accum: Some(StreamAccum::default()),
            ..RowData::default()
        });
        s.live = true;
        let (tx, rx) = std::sync::mpsc::channel();
        s.inbox = Some(rx);
        tx.send(crate::stream::SseFrame::new(
            "delta",
            serde_json::json!({"kind":"text","text":"partial"}),
        ))
        .unwrap();
        drop(tx);
        let mut run_tx = rune::Tx::default();
        assert!(drain_run_inbox(&mut s, 0.0, &mut run_tx));
        assert!(!s.live);
        assert!(
            s.rows
                .iter()
                .any(|row| row.role == "error" && row.body.contains("Lost the run feed")),
            "a dropped feed must surface an error, not a completed answer"
        );
    }

    #[test]
    fn coalescing_one_user_turn_keeps_one_trace_and_folds_interim_reply() {
        use super::*;
        let mut rows = vec![
            RowData {
                key: "u".to_string(),
                role: "user",
                body: "ask dev".to_string(),
                at: "2026-12-01T17:11:56Z".to_string(),
                ..RowData::default()
            },
            RowData {
                key: "a".to_string(),
                role: "agent",
                body: "queued".to_string(),
                final_text: "queued".to_string(),
                duration: "8s".to_string(),
                show_trace: true,
                activity: vec![StreamSegment::Text {
                    text: "I called Dev".to_string(),
                    agent: None,
                }],
                ..RowData::default()
            },
            RowData {
                key: "b".to_string(),
                role: "agent",
                body: "answer".to_string(),
                final_text: "answer".to_string(),
                duration: "2s".to_string(),
                show_trace: true,
                ..RowData::default()
            },
        ];
        coalesce_agent_turns(&mut rows);
        assert_eq!(rows.len(), 2, "one user row and one owner row");
        assert_eq!(rows[1].key, "b");
        assert_eq!(rows[1].duration, "10s");
        assert_eq!(rows[1].final_text, "answer");
        assert_eq!(rows[1].turn_runs.len(), 2, "both runs stay in the turn");
        assert_eq!(
            rows[1].turn_runs[0]
                .activity
                .iter()
                .filter_map(|segment| match segment {
                    StreamSegment::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            vec!["I called Dev"],
            "the earlier run's activity stays in its own run"
        );
        assert_eq!(
            rows[1].turn_runs[0].final_text, "queued",
            "the earlier answer is a text block, not commentary"
        );
        assert_eq!(rows[1].turn_runs[1].final_text, "answer");
    }

    #[test]
    fn coalescing_stop_keeps_only_the_red_error_notice() {
        use super::*;
        let mut rows = vec![
            RowData {
                key: "u".to_string(),
                role: "user",
                body: "stop".to_string(),
                ..RowData::default()
            },
            RowData {
                key: "partial".to_string(),
                role: "agent",
                duration: "5s".to_string(),
                show_trace: true,
                stopped: true,
                ..RowData::default()
            },
            RowData {
                key: "empty".to_string(),
                role: "agent",
                ..RowData::default()
            },
            RowData {
                key: "event".to_string(),
                role: "agent",
                event: "aborted".to_string(),
                ..RowData::default()
            },
            RowData {
                key: "err".to_string(),
                role: "error",
                body: "Run aborted.".to_string(),
                ..RowData::default()
            },
        ];
        coalesce_agent_turns(&mut rows);
        assert!(
            rows.iter().all(|row| row.event != "aborted"),
            "the duplicate Session aborted divider is gone"
        );
        assert!(
            rows.iter().all(|row| row.key != "empty"),
            "the empty agent copy is gone"
        );
        assert!(
            rows.iter()
                .any(|row| row.role == "error" && row.body == "Run aborted."),
            "the red error notice survives"
        );
    }
}

#[cfg(test)]
mod scroll_place_tests {
    use super::ScrollPlace;

    #[test]
    fn place_is_the_first_row_under_the_viewport_top() {
        let mut p = ScrollPlace::default();
        p.viewport.set([0.0, 100.0, 0.0, 400.0]);
        p.row("a").set([0.0, 0.0, 0.0, 80.0]);
        p.row("b").set([0.0, 80.0, 0.0, 80.0]);
        p.visible
            .borrow_mut()
            .extend(["a".to_string(), "b".to_string()]);
        p.at_end = false;
        assert_eq!(p.place(), Some(("b".to_string(), -20.0)));
    }

    #[test]
    fn at_end_has_no_place_and_restore_copies_the_last_one() {
        let mut p = ScrollPlace::default();
        p.viewport.set([0.0, 100.0, 0.0, 400.0]);
        p.row("a").set([0.0, 90.0, 0.0, 80.0]);
        p.visible.borrow_mut().push("a".to_string());
        p.at_end = false;
        p.at_end_live.set(0.0);
        assert_eq!(p.at_end_live.get(), 0.0, "end live is not at the end");
        assert_eq!(
            p.place(),
            Some(("a".to_string(), -10.0)),
            "place before capture"
        );
        p.capture();
        assert_eq!(p.last, Some(("a".to_string(), -10.0)));
        p.request_restore();
        assert_eq!(p.take_restore(), Some(("a".to_string(), -10.0)));
        assert!(p.take_restore().is_none());
    }
}
