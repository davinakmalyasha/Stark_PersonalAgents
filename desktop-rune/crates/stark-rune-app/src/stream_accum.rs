//! Shared SSE stream accumulator — direct port of
//! The original design stream accumulator.
//!
//! Every surface (chat, pipeline, subagents) folds deltas through this one
//! implementation so live reasoning, tool pills, retries and the final
//! timeline behave identically. Pure data + `serde_json`: no UI, no async.

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};

/// One tool call in the live timeline (`LiveToolEvent`).
/// Follows `vendor/opencode/packages/desktop/crates/opencode-kit/src/model/mod.rs:270-276`.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveToolEvent {
    pub id: String,
    pub name: String,
    pub args: Option<String>,
    pub status: ToolStatus,
    pub ok: Option<bool>,
    pub ms: Option<u64>,
    pub preview: Option<String>,
    pub agent: Option<String>,
    pub children: Vec<ChildRef>,
    /// Child session id for `subagent`/`task`/`delegate` calls, as upstream
    /// carries it in `metadata.sessionID` (`subagent.ts:190-194`).
    pub child_session: Option<String>,
    /// `metadata.status` for background subagent calls (`"running"` while
    /// the child execution continues after the tool part completes).
    pub background_status: Option<String>,
    /// Full structured tool metadata from the live `tool_finished` delta
    /// (`metadata`: shell output/exit, edit/patch file diffs, subagent
    /// session, …), retained verbatim so the canonical transcript bridge can
    /// build byte-identical tool payloads and so reloads keep them.
    pub metadata: Option<Value>,
}

/// Follows `vendor/opencode/packages/desktop/crates/opencode-kit/src/model/mod.rs:270-276`:
/// `Pending` (input streaming) -> `Running` -> `Completed|Error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Pending,
    Running,
    Completed,
    Error,
}

impl ToolStatus {
    pub fn is_running(self) -> bool {
        matches!(self, ToolStatus::Pending | ToolStatus::Running)
    }

    /// Terminal (`Completed|Error`): no further live updates apply
    /// (upstream `message-updater`: success only from `running`, failure
    /// only from `streaming|running`).
    pub fn is_done(self) -> bool {
        matches!(self, ToolStatus::Completed | ToolStatus::Error)
    }

    /// Wire name used in snapshots/persistence (`parse.rs:63-66`).
    pub fn wire(self) -> &'static str {
        match self {
            ToolStatus::Pending => "pending",
            ToolStatus::Running => "running",
            ToolStatus::Completed => "completed",
            ToolStatus::Error => "error",
        }
    }
}

/// Structured live child session reference (`ChildReference`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChildRef {
    pub chat_id: String,
    pub job_id: Option<String>,
    pub agent_name: Option<String>,
    pub label: Option<String>,
    pub workspace_id: Option<String>,
}

/// Ordered live timeline (`StreamSegment`).
#[derive(Debug, Clone, PartialEq)]
pub enum StreamSegment {
    Reasoning {
        text: String,
        agent: Option<String>,
        /// How long the model spent in this thought, once it finished.
        ms: Option<u64>,
    },
    Text {
        text: String,
        agent: Option<String>,
    },
    // Boxed like upstream `Part::Tool(Box<ToolPart>)`: the payload dwarfs
    // the text variants (clippy `large_enum_variant`).
    Tool {
        ev: Box<LiveToolEvent>,
    },
}

impl StreamSegment {
    pub fn is_tool(&self) -> bool {
        matches!(self, StreamSegment::Tool { .. })
    }

    pub fn text_of(&self) -> Option<&str> {
        match self {
            StreamSegment::Reasoning { text, .. } | StreamSegment::Text { text, .. } => Some(text),
            StreamSegment::Tool { .. } => None,
        }
    }
}

/// Persisted trace step (`TraceStep` in `logParser.ts`), trimmed to the
/// fields the chats UI reads. Legacy rows only; new runs persist
/// `liveTimeline`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TraceStep {
    pub id: String,
    /// `"tool" | "command" | "system" | "thought" | …`
    pub kind: String,
    pub agent: String,
    pub title: String,
    pub content: String,
    pub tool_name: String,
    pub child_id: Option<String>,
    pub label: Option<String>,
    pub child_name: Option<String>,
    pub child_workspace: Option<String>,
    pub is_error: bool,
}

impl TraceStep {
    /// The reference UI `hasRenderableTraceSteps` for one step.
    pub fn renderable(&self) -> bool {
        self.child_id.is_some()
            || self.kind == "tool"
            || self.kind == "command"
            || !self.content.trim().is_empty()
    }
}

/// Reconnect status (`RetryNotice`). Ephemeral transport state.
#[derive(Debug, Clone, PartialEq)]
pub struct RetryNotice {
    pub attempt: u64,
    pub max: u64,
    /// Wall-clock millis when the notice arrived.
    pub at: u64,
}

/// Compaction / context notice (`RunStatusNotice`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RunStatusNotice {
    pub kind: String,
    pub reason: Option<String>,
    pub tokens_before: Option<u64>,
    pub tokens_after: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// Compaction failure `{type, message}` from the delta payload.
    pub error_type: Option<String>,
    pub error_message: Option<String>,
}

/// Per-run token totals used by the message footer and persistence.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RunUsage {
    pub input: u64,
    pub output: u64,
    pub cache_hit: u64,
    pub cost: f64,
}

impl RunUsage {
    pub fn add(&mut self, input: u64, output: u64, cache_hit: u64, cost: f64) {
        self.input += input;
        self.output += output;
        self.cache_hit += cache_hit;
        self.cost += cost;
    }

    /// `TokenUsage` shape the backend persists in `metadata.usage`.
    pub fn to_json(&self) -> Value {
        json!({
            "calls": [],
            "total_input_tokens": self.input,
            "total_output_tokens": self.output,
            "total_cache_hit_tokens": self.cache_hit,
            "total_cache_miss_tokens": self.input.saturating_sub(self.cache_hit),
            "total_cost": self.cost,
        })
    }

    /// Canonical `TokenUsage.Info` shape: `input` is cache-miss input,
    /// `cache.read` is cached input, and `output` excludes reasoning.
    pub fn from_canonical(tokens: &Value, cost: f64) -> Self {
        let n = |keys: &[&str]| -> u64 {
            keys.iter()
                .find_map(|key| tokens.get(*key).and_then(Value::as_u64))
                .unwrap_or(0)
        };
        let cache = tokens.get("cache");
        let cache_read = cache
            .and_then(|c| c.get("read"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_write = cache
            .and_then(|c| c.get("write"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let input = n(&["input"])
            .saturating_add(cache_read)
            .saturating_add(cache_write);
        let output = n(&["output"]).saturating_add(n(&["reasoning"]));
        Self {
            input,
            output,
            cache_hit: cache_read,
            cost,
        }
    }

    pub fn from_json(v: &Value) -> Self {
        let u = |key: &str| v.get(key).and_then(Value::as_u64).unwrap_or(0);
        Self {
            input: u("total_input_tokens").max(u("input")),
            output: u("total_output_tokens").max(u("output")),
            cache_hit: u("total_cache_hit_tokens").max(u("cached_tokens")),
            cost: v
                .get("total_cost")
                .or_else(|| v.get("cost"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
        }
    }
}

/// Tokens/sec smoothing (`RateAccum`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RateAccum {
    pub last_ts: u64,
    pub last_chars: usize,
    pub ema: f64,
}

impl RateAccum {
    pub fn rounded(&self) -> f64 {
        self.ema.round()
    }
}

/// One canonical text/reasoning part mapped onto its rendered segment.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CanonicalPartRef {
    pub step_id: String,
    pub is_reasoning: bool,
    pub ordinal: usize,
    pub segment: usize,
    pub started_ms: u64,
}

/// Full live accumulator (`StreamAccum`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StreamAccum {
    pub text: String,
    pub reasoning: String,
    /// Start of the current reasoning run, used to stamp its `ms` when the
    /// next tool, commentary, or final answer arrives.
    pub reasoning_since: Option<u64>,
    pub agent: String,
    /// Canonical step model (`session.step.started`'s `model` object:
    /// `{providerID, id, variant?}`), stamped onto the row metadata at
    /// sync so settled footers name the model that actually ran (ledger
    /// gap 9; Stark deltas carry no model identity).
    pub model: Option<Value>,
    pub segments: Vec<StreamSegment>,
    pub tool_events: Vec<LiveToolEvent>,
    pub retry: Option<RetryNotice>,
    pub status: Option<RunStatusNotice>,
    /// `outputs.agent_report` from the last `state` frame — the persistence
    /// fallback when no text delta arrived.
    pub report: String,
    /// Latest `state.token_usage` payload, preserved verbatim for persistence.
    pub usage_json: Option<Value>,
    /// Per-run totals folded from usage deltas (fallback when no state frame).
    pub usage: RunUsage,
    /// Tok/s smoothing for the live dock pill.
    pub rate: RateAccum,
    /// `state.artifacts` (kept for parity; chats never render the panel, but
    /// The persisted metadata shape matches the reference UI).
    pub artifacts: Option<Value>,
    /// Last backend state error, if any.
    pub state_error: Option<String>,
    /// Canonical `session.text.*` / `session.reasoning.*` part spans. Makes
    /// live delivery + durable replay idempotent: replaying the same part
    /// updates its segment instead of appending a second one.
    pub canonical_parts: Vec<CanonicalPartRef>,
}

/// One delta frame, normalized from JSON. `usage` is handled separately by
/// The transport layer (it feeds the dock totals too).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Delta {
    pub kind: String,
    pub text: String,
    pub agent: Option<String>,
    pub tool: Option<String>,
    pub args: Option<String>,
    pub ok: Option<bool>,
    pub ms: Option<u64>,
    pub children: Vec<ChildRef>,
    pub status: Option<RunStatusNotice>,
    /// Tool-call id (`id`/`call_id`) when the server sent one. Upstream
    /// `session.tool.called` is keyed by it; legacy live frames omitted it,
    /// in which case the accumulator minted one.
    pub id: Option<String>,
    /// Durable-only text field (preview). Kept distinct from `text`.
    pub preview: Option<String>,
    /// Child session id for subagent/task/delegate parts
    /// (`metadata.sessionID` else `input.sessionID`).
    pub child_session: Option<String>,
    /// Background subagent status (`metadata.status == "running"`).
    pub background_status: Option<String>,
    /// Structured tool metadata (`metadata` on `tool_finished`): file diffs,
    /// shell records, subagent linkage — kept whole for the canonical bridge.
    pub metadata: Option<Value>,
}

impl Delta {
    pub fn from_value(v: &Value) -> Self {
        let s = |key: &str| {
            v.get(key)
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .filter(|s| !s.is_empty())
        };
        let children = v
            .get("children")
            .and_then(Value::as_array)
            .map(|rows| rows.iter().filter_map(parse_child).collect())
            .unwrap_or_default();
        let status = v.get("status").and_then(parse_status);
        // Upstream carries the child in `metadata.sessionID`, the input in
        // `input.sessionID`. Stark's live frames carry it at the top level
        // (`sessionID`/`session_id`/`chat_id` on tool_finished). Read all.
        let metadata = v.get("metadata");
        let input = v.get("input");
        let child_session = metadata
            .and_then(|m| m.get("sessionID").or_else(|| m.get("session_id")))
            .or_else(|| input.and_then(|i| i.get("sessionID").or_else(|| i.get("session_id"))))
            .or_else(|| v.get("sessionID").or_else(|| v.get("session_id")))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string);
        let background_status = metadata
            .and_then(|m| m.get("status"))
            .or_else(|| v.get("status").filter(|st| st.is_string()))
            .and_then(Value::as_str)
            .map(str::to_string);
        Self {
            kind: s("kind").unwrap_or_default(),
            // Durable `tool_finished` rollouts carry `preview`, not `text`.
            text: s("text").or_else(|| s("preview")).unwrap_or_default(),
            agent: s("agent"),
            tool: s("tool"),
            args: s("args"),
            ok: v.get("ok").and_then(Value::as_bool),
            ms: v.get("ms").and_then(Value::as_u64),
            children,
            status,
            id: s("id").or_else(|| s("call_id")),
            preview: s("preview"),
            child_session,
            background_status,
            metadata: v.get("metadata").cloned(),
        }
    }
}

fn parse_child(v: &Value) -> Option<ChildRef> {
    let chat_id = v
        .get("chatId")
        .or_else(|| v.get("chat_id"))
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if chat_id.is_empty() {
        return None;
    }
    let opt = |key: &str| {
        v.get(key)
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .filter(|s| !s.is_empty())
    };
    Some(ChildRef {
        chat_id,
        job_id: opt("jobId").or_else(|| opt("job_id")),
        agent_name: opt("agentName").or_else(|| opt("agent_name")),
        label: opt("label"),
        workspace_id: opt("workspaceId").or_else(|| opt("workspace_id")),
    })
}

pub fn parse_status(v: &Value) -> Option<RunStatusNotice> {
    let kind = v.get("kind").and_then(Value::as_str)?.to_string();
    Some(RunStatusNotice {
        kind,
        reason: v
            .get("reason")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        tokens_before: v.get("tokens_before").and_then(Value::as_u64),
        tokens_after: v.get("tokens_after").and_then(Value::as_u64),
        input_tokens: v.get("input_tokens").and_then(Value::as_u64),
        output_tokens: v.get("output_tokens").and_then(Value::as_u64),
        error_type: v
            .get("error")
            .and_then(|error| error.get("type"))
            .and_then(Value::as_str)
            .map(ToString::to_string),
        error_message: v
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .map(ToString::to_string),
    })
}

/// Append one Code Mode inner-call row to an execute event's
/// `metadata.toolCalls`, creating the metadata object on first use.
fn push_inner_call(ev: &mut LiveToolEvent, row: Value) {
    let metadata = ev.metadata.get_or_insert_with(|| json!({}));
    if !metadata.is_object() {
        *metadata = json!({});
    }
    let calls = metadata
        .as_object_mut()
        .expect("execute metadata object")
        .entry("toolCalls".to_string())
        .or_insert_with(|| json!([]));
    if !calls.is_array() {
        *calls = json!([]);
    }
    calls.as_array_mut().expect("toolCalls array").push(row);
}

/// The newest still-open inner-call row for `name` (by id when the wire
/// carried one), for folding a finish onto its start.
fn find_inner_call_mut<'a>(
    ev: &'a mut LiveToolEvent,
    id: Option<&str>,
    name: &str,
) -> Option<&'a mut Value> {
    let calls = ev
        .metadata
        .as_mut()?
        .as_object_mut()?
        .get_mut("toolCalls")?
        .as_array_mut()?;
    calls.iter_mut().rev().find(|row| {
        let row_id = row.get("id").and_then(Value::as_str);
        let row_tool = row.get("tool").and_then(Value::as_str);
        let row_status = row.get("status").and_then(Value::as_str);
        row_tool == Some(name)
            && row_status != Some("completed")
            && row_status != Some("error")
            && id.is_none_or(|want| row_id == Some(want))
    })
}

impl StreamAccum {
    /// Stamp the latest thought with the time it took once any other segment
    /// follows it. The persisted `liveTimeline` carries this `ms`, so a
    /// completed "Thought for 4s" survives history loads.
    pub(crate) fn close_reasoning(&mut self, now: u64) {
        let Some(start) = self.reasoning_since.take() else {
            return;
        };
        if let Some(StreamSegment::Reasoning { ms, .. }) = self
            .segments
            .iter_mut()
            .rev()
            .find(|segment| matches!(segment, StreamSegment::Reasoning { .. }))
        {
            *ms = Some(now.saturating_sub(start));
        }
    }

    fn append_segment(&mut self, kind: SegmentKind, text: &str, agent: Option<&str>) {
        if text.is_empty() {
            return;
        }
        if let Some(last) = self.segments.last_mut() {
            match (last, kind) {
                (
                    StreamSegment::Reasoning {
                        text: t, agent: a, ..
                    },
                    SegmentKind::Reasoning,
                )
                | (StreamSegment::Text { text: t, agent: a }, SegmentKind::Text) => {
                    t.push_str(text);
                    if let Some(agent) = agent {
                        *a = Some(agent.to_string());
                    }
                    return;
                }
                _ => {}
            }
        }
        let agent = agent.map(ToString::to_string);
        self.segments.push(match kind {
            SegmentKind::Reasoning => StreamSegment::Reasoning {
                text: text.to_string(),
                agent,
                ms: None,
            },
            SegmentKind::Text => StreamSegment::Text {
                text: text.to_string(),
                agent,
            },
        });
        self.cap_segments();
    }

    fn cap_segments(&mut self) {
        if self.segments.len() > 300 {
            let excess = self.segments.len() - 300;
            self.segments.drain(..excess);
        }
    }

    fn push_tool(&mut self, ev: LiveToolEvent) {
        self.tool_events.push(ev.clone());
        if self.tool_events.len() > 50 {
            let excess = self.tool_events.len() - 50;
            self.tool_events.drain(..excess);
        }
        self.segments.push(StreamSegment::Tool { ev: Box::new(ev) });
        self.cap_segments();
    }

    /// Record a canonical `session.step.started` identity (model + scope
    /// agent). Later steps win, matching the wire order.
    pub fn note_step_model(&mut self, model: Option<Value>, agent: Option<String>) {
        if model.is_some() {
            self.model = model;
        }
        if let Some(agent) = agent.filter(|a| !a.is_empty()) {
            self.agent = agent;
        }
    }

    fn sync_tool(&mut self, id: &str) {
        let Some(ev) = self.tool_events.iter().find(|e| e.id == id).cloned() else {
            return;
        };
        for segment in &mut self.segments {
            if let StreamSegment::Tool { ev: current } = segment {
                if current.id == id {
                    **current = ev;
                    return;
                }
            }
        }
    }

    /// Clear the live turn before a durable replay rebuilds it.
    ///
    /// Mirrors the TS `reset` delta: transcript content, retry/status, and the
    /// rate history clear; usage/report/artifacts stay because `/api/state`
    /// owns those and replay skips durable usage events.
    pub fn reset(&mut self) {
        self.text.clear();
        self.reasoning.clear();
        self.reasoning_since = None;
        self.agent.clear();
        self.segments.clear();
        self.tool_events.clear();
        self.retry = None;
        self.status = None;
        self.rate = RateAccum::default();
        self.canonical_parts.clear();
    }

    /// Recompute the plain text/reasoning aggregates from canonical segments.
    fn sync_canonical_aggregates(&mut self) {
        let mut text = String::new();
        let mut reasoning = String::new();
        for segment in &self.segments {
            match segment {
                StreamSegment::Text { text: part, .. } => text.push_str(part),
                StreamSegment::Reasoning { text: part, .. } => reasoning.push_str(part),
                StreamSegment::Tool { .. } => {}
            }
        }
        self.text = text;
        self.reasoning = reasoning;
    }

    fn canonical_part_index(&mut self, step_id: &str, is_reasoning: bool, ordinal: usize) -> usize {
        if let Some(pos) = self.canonical_parts.iter().position(|part| {
            part.step_id == step_id && part.is_reasoning == is_reasoning && part.ordinal == ordinal
        }) {
            if self.canonical_parts[pos].segment < self.segments.len() {
                return self.canonical_parts[pos].segment;
            }
        }
        self.canonical_parts.retain(|part| {
            !(part.step_id == step_id
                && part.is_reasoning == is_reasoning
                && part.ordinal == ordinal)
        });
        let agent = (!self.agent.is_empty()).then(|| self.agent.clone());
        let segment = if is_reasoning {
            StreamSegment::Reasoning {
                text: String::new(),
                agent,
                ms: None,
            }
        } else {
            StreamSegment::Text {
                text: String::new(),
                agent,
            }
        };
        let index = self.segments.len();
        self.segments.push(segment);
        self.canonical_parts.push(CanonicalPartRef {
            step_id: step_id.to_string(),
            is_reasoning,
            ordinal,
            segment: index,
            started_ms: 0,
        });
        index
    }

    /// `session.step.started`: identity and model of the step.
    pub fn canonical_step_started(
        &mut self,
        _step_id: &str,
        model: Option<Value>,
        agent: Option<String>,
    ) {
        self.note_step_model(model, agent);
        self.retry = None;
    }

    /// `session.text.started` / `session.reasoning.started`.
    pub fn canonical_part_started(
        &mut self,
        step_id: &str,
        is_reasoning: bool,
        ordinal: usize,
        now: u64,
    ) {
        self.retry = None;
        if let Some(pos) = self.canonical_parts.iter().position(|part| {
            part.step_id == step_id && part.is_reasoning == is_reasoning && part.ordinal == ordinal
        }) {
            let segment = self.canonical_parts[pos].segment;
            if segment < self.segments.len() {
                match &mut self.segments[segment] {
                    StreamSegment::Text { text, .. } => text.clear(),
                    StreamSegment::Reasoning { text, ms, .. } => {
                        text.clear();
                        *ms = None;
                    }
                    StreamSegment::Tool { .. } => {}
                }
                self.canonical_parts[pos].started_ms = now;
                self.sync_canonical_aggregates();
                if is_reasoning {
                    self.reasoning_since = Some(now);
                }
                return;
            }
        }
        let segment = self.canonical_part_index(step_id, is_reasoning, ordinal);
        if let Some(part) = self
            .canonical_parts
            .iter_mut()
            .find(|part| part.segment == segment)
        {
            part.started_ms = now;
        }
        if is_reasoning {
            self.reasoning_since = Some(now);
        }
    }

    /// `session.text.delta` / `session.reasoning.delta`.
    pub fn canonical_part_delta(
        &mut self,
        step_id: &str,
        is_reasoning: bool,
        ordinal: usize,
        delta: &str,
        now: u64,
    ) {
        self.retry = None;
        let segment = self.canonical_part_index(step_id, is_reasoning, ordinal);
        if let Some(part) = self
            .canonical_parts
            .iter_mut()
            .find(|part| part.segment == segment && part.started_ms == 0)
        {
            part.started_ms = now;
        }
        match self.segments.get_mut(segment) {
            Some(StreamSegment::Text { text, .. }) => {
                text.push_str(delta);
                self.text.push_str(delta);
            }
            Some(StreamSegment::Reasoning { text, .. }) => {
                text.push_str(delta);
                self.reasoning.push_str(delta);
            }
            _ => {}
        }
        if is_reasoning && self.reasoning_since.is_none() {
            self.reasoning_since = Some(now);
        }
    }

    /// `session.text.ended` / `session.reasoning.ended`: exact part text.
    pub fn canonical_part_ended(
        &mut self,
        step_id: &str,
        is_reasoning: bool,
        ordinal: usize,
        full_text: &str,
        now: u64,
    ) {
        let segment = self.canonical_part_index(step_id, is_reasoning, ordinal);
        let started = self
            .canonical_parts
            .iter()
            .find(|part| part.segment == segment)
            .map(|part| part.started_ms)
            .unwrap_or(0);
        match self.segments.get_mut(segment) {
            Some(StreamSegment::Text { text, .. }) => *text = full_text.to_string(),
            Some(StreamSegment::Reasoning { text, ms, .. }) => {
                *text = full_text.to_string();
                if is_reasoning && started > 0 && now > started {
                    *ms = Some(now - started);
                }
            }
            _ => {}
        }
        if is_reasoning {
            self.reasoning_since = None;
        }
        self.sync_canonical_aggregates();
    }

    fn canonical_tool_index(&mut self, id: &str) -> Option<usize> {
        self.tool_events
            .iter()
            .rposition(|event| !id.is_empty() && event.id == id)
    }

    fn ensure_canonical_tool(&mut self, id: &str, name: Option<&str>) -> usize {
        if let Some(index) = self.canonical_tool_index(id) {
            if let Some(name) = name.filter(|name| !name.is_empty()) {
                self.tool_events[index].name = name.to_string();
            }
            return index;
        }
        let now = crate::clock::now_millis();
        let event = LiveToolEvent {
            id: if id.is_empty() {
                next_tool_id(now)
            } else {
                id.to_string()
            },
            name: name.unwrap_or("tool").to_string(),
            args: None,
            status: ToolStatus::Pending,
            ok: None,
            ms: None,
            preview: None,
            agent: (!self.agent.is_empty()).then(|| self.agent.clone()),
            children: Vec::new(),
            child_session: None,
            background_status: None,
            metadata: None,
        };
        self.push_tool(event);
        self.tool_events.len() - 1
    }

    fn canonical_tool_metadata(ev: &mut LiveToolEvent, metadata: &Value) {
        if !metadata.is_object() {
            return;
        }
        ev.children = metadata
            .get("children")
            .and_then(Value::as_array)
            .map(|rows| rows.iter().filter_map(parse_child).collect())
            .unwrap_or_default();
        ev.child_session = metadata
            .get("sessionID")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| ev.children.first().map(|child| child.chat_id.clone()));
        ev.background_status = metadata
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_string);
    }

    /// `session.tool.input.started`.
    pub fn canonical_tool_input_started(&mut self, id: &str, name: &str) {
        self.retry = None;
        let index = self.ensure_canonical_tool(id, Some(name));
        self.tool_events[index].status = ToolStatus::Pending;
        let id = self.tool_events[index].id.clone();
        self.sync_tool(&id);
    }

    /// `session.tool.input.delta`.
    pub fn canonical_tool_input_delta(&mut self, id: &str, delta: &str) {
        let index = self.ensure_canonical_tool(id, None);
        let event = &mut self.tool_events[index];
        event.args.get_or_insert_with(String::new).push_str(delta);
        let id = event.id.clone();
        self.sync_tool(&id);
    }

    /// `session.tool.input.ended`.
    pub fn canonical_tool_input_ended(&mut self, id: &str, text: &str) {
        let index = self.ensure_canonical_tool(id, None);
        self.tool_events[index].args = Some(text.to_string());
        let id = self.tool_events[index].id.clone();
        self.sync_tool(&id);
    }

    /// `session.tool.called`.
    pub fn canonical_tool_called(&mut self, id: &str, input: &Value) {
        self.retry = None;
        let index = self.ensure_canonical_tool(id, None);
        let event = &mut self.tool_events[index];
        event.status = ToolStatus::Running;
        let args = if input.is_null() {
            "{}".to_string()
        } else {
            serde_json::to_string(input).unwrap_or_else(|_| "{}".to_string())
        };
        event.args = Some(args);
        let id = event.id.clone();
        self.sync_tool(&id);
    }

    /// `session.tool.progress`.
    pub fn canonical_tool_progress(&mut self, id: &str, name: &str, metadata: &Value) {
        if !metadata.is_object() {
            return;
        }
        let target = self.canonical_tool_index(id).or_else(|| {
            (!name.is_empty()).then(|| {
                self.tool_events
                    .iter()
                    .rposition(|event| !event.status.is_done() && event.name == name)
            })?
        });
        let Some(index) = target else { return };
        let event = &mut self.tool_events[index];
        match (&mut event.metadata, metadata) {
            (Some(Value::Object(existing)), Value::Object(progress)) => {
                for (key, value) in progress {
                    existing.insert(key.clone(), value.clone());
                }
            }
            (slot, progress) => *slot = Some(progress.clone()),
        }
        let id = event.id.clone();
        self.sync_tool(&id);
    }

    /// `session.tool.success` / `session.tool.failed`.
    pub fn canonical_tool_finished(
        &mut self,
        id: &str,
        ok: bool,
        text: &str,
        metadata: Option<&Value>,
    ) {
        self.retry = None;
        let index = self.ensure_canonical_tool(id, None);
        let event = &mut self.tool_events[index];
        event.status = if ok {
            ToolStatus::Completed
        } else {
            ToolStatus::Error
        };
        event.ok = Some(ok);
        if !text.is_empty() {
            event.preview = Some(text.to_string());
        }
        if let Some(metadata) = metadata.filter(|value| value.is_object()) {
            event.metadata = Some(metadata.clone());
            Self::canonical_tool_metadata(event, metadata);
        }
        if event.children.is_empty() {
            event.children = legacy_child_refs(text);
        }
        if event.child_session.is_none() {
            event.child_session = event.children.first().map(|child| child.chat_id.clone());
        }
        let id = event.id.clone();
        self.sync_tool(&id);
    }

    /// `session.usage.updated`: session-cumulative usage.
    pub fn canonical_usage_updated(&mut self, tokens: &Value, cost: f64) {
        let usage = RunUsage::from_canonical(tokens, cost);
        self.usage_json = Some(usage.to_json());
        self.usage = usage;
    }

    /// `session.retry.scheduled`.
    pub fn canonical_retry_scheduled(&mut self, attempt: u64, at: i64) {
        self.retry = Some(RetryNotice {
            attempt,
            max: 0,
            at: u64::try_from(at).unwrap_or(0),
        });
    }

    /// `session.compaction.{started,ended,failed}`.
    pub fn canonical_compaction(&mut self, event: &str, data: &Value) {
        let reason = data
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_string);
        let tokens = data.get("tokens");
        let token = |key: &str| {
            tokens
                .and_then(|t| t.get(key))
                .or_else(|| tokens.and_then(|t| t.get("cache")).and_then(|c| c.get(key)))
                .and_then(Value::as_u64)
        };
        let error = data.get("error");
        self.status = Some(RunStatusNotice {
            kind: match event {
                "session.compaction.started" => "compaction_started",
                "session.compaction.failed" => "compaction_failed",
                _ => "compaction_completed",
            }
            .to_string(),
            reason,
            tokens_before: None,
            tokens_after: None,
            input_tokens: token("input"),
            output_tokens: token("output"),
            error_type: error
                .and_then(|e| e.get("type"))
                .and_then(Value::as_str)
                .map(str::to_string),
            error_message: error
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .map(str::to_string),
        });
    }

    /// Append a completed durable item. Unlike a live delta it is neither a
    /// token fragment nor a retry notice, so it appends verbatim and leaves
    /// The token-rate meter alone.
    pub fn apply_snapshot(&mut self, delta: &Delta) -> bool {
        match delta.kind.as_str() {
            "text_snapshot" => {
                self.retry = None;
                if let Some(agent) = &delta.agent {
                    self.agent = agent.clone();
                }
                self.text.push_str(&delta.text);
                self.append_segment(SegmentKind::Text, &delta.text, delta.agent.as_deref());
                true
            }
            "reasoning_snapshot" => {
                self.retry = None;
                if let Some(agent) = &delta.agent {
                    self.agent = agent.clone();
                }
                self.reasoning.push_str(&delta.text);
                self.append_segment(SegmentKind::Reasoning, &delta.text, delta.agent.as_deref());
                true
            }
            _ => false,
        }
    }

    /// Fold one delta. Returns the rounded tok/s rate (matches
    /// `applyDeltaToAccum`).
    pub fn apply(&mut self, rate: &mut RateAccum, delta: &Delta, now: u64) -> f64 {
        if delta.kind.is_empty() {
            return rate.rounded();
        }
        // A finished compaction notice is one-shot; let it clear as soon as
        // The run produces its next output instead of pinning it all turn.
        if self
            .status
            .as_ref()
            .is_some_and(|status| status.kind != "compaction_started")
            && matches!(
                delta.kind.as_str(),
                "text" | "reasoning" | "tool_started" | "tool_finished"
            )
        {
            self.status = None;
        }
        if delta.kind != "reasoning" {
            self.close_reasoning(now);
        }
        // Code Mode inner calls fold into the open `execute` call's
        // `metadata.toolCalls` (canonical flattening reads them there);
        // sibling segments would double-count every inner call beside the
        // execute card. Inner deltas carry no call id on Stark's wire, so
        // finishes match the newest open row with the same tool name.
        let inner_index = if matches!(delta.kind.as_str(), "tool_started" | "tool_finished")
            && delta.tool.as_deref() != Some("execute")
        {
            self.tool_events
                .iter()
                .rposition(|ev| ev.name == "execute" && !ev.status.is_done())
        } else {
            None
        };
        if let Some(index) = inner_index {
            self.retry = None;
            let parent_id = self.tool_events[index].id.clone();
            let ev = &mut self.tool_events[index];
            let name = delta.tool.clone().unwrap_or_else(|| "tool".to_string());
            if delta.kind == "tool_started" {
                let input = delta
                    .args
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    .unwrap_or_else(|| json!({}));
                push_inner_call(
                    ev,
                    json!({
                        "id": delta.id.clone(),
                        "tool": name,
                        "status": "running",
                        "input": input,
                    }),
                );
            } else if let Some(row) = find_inner_call_mut(ev, delta.id.as_deref(), &name) {
                let object = row.as_object_mut().expect("inner call row object");
                object.insert(
                    "status".to_string(),
                    json!(if delta.ok == Some(false) {
                        "error"
                    } else {
                        "completed"
                    }),
                );
                let output = if !delta.text.is_empty() {
                    delta.text.clone()
                } else {
                    delta.preview.clone().unwrap_or_default()
                };
                if !output.is_empty() {
                    object.insert("output".to_string(), json!(output));
                }
                if let Some(metadata) = &delta.metadata {
                    object.insert("metadata".to_string(), metadata.clone());
                }
            }
            self.sync_tool(&parent_id);
            return rate.rounded();
        }
        match delta.kind.as_str() {
            "reasoning" => {
                self.retry = None;
                if self.reasoning_since.is_none() {
                    self.reasoning_since = Some(now);
                }
                self.reasoning.push_str(&delta.text);
                self.append_segment(SegmentKind::Reasoning, &delta.text, delta.agent.as_deref());
            }
            "text" => {
                let (retry, rest) = extract_retry_notices(&delta.text, now);
                if let Some(retry) = retry {
                    self.retry = Some(retry);
                }
                if rest.trim().is_empty() {
                    if let Some(agent) = &delta.agent {
                        self.agent = agent.clone();
                    }
                    return rate.rounded();
                }
                // Real output means the stream reconnected.
                self.retry = None;
                let chars = rest.chars().count();
                if rate.last_ts > 0 {
                    let dt = (now.saturating_sub(rate.last_ts).max(16) as f64) / 1000.0;
                    let r = chars as f64 / 4.0 / dt;
                    rate.ema = if rate.ema == 0.0 {
                        r
                    } else {
                        rate.ema * 0.8 + r * 0.2
                    };
                }
                rate.last_ts = now;
                rate.last_chars = chars;
                self.text.push_str(&rest);
                self.append_segment(SegmentKind::Text, &rest, delta.agent.as_deref());
            }
            "status" => {
                if let Some(status) = &delta.status {
                    self.status = Some(status.clone());
                }
            }
            // Code Mode `execute` progress publication: call rows/file diffs
            // ride in `metadata` (upstream `context.progress`). Fold them
            // onto the running execute call so its card (and the persisted
            // timeline) carries the same facts Desktop shows; a progress
            // frame with no open call is dropped, never a phantom card.
            "tool_progress" => {
                self.retry = None;
                if let Some(metadata) = &delta.metadata {
                    let target = delta.id.as_ref().and_then(|id| {
                        self.tool_events
                            .iter()
                            .rposition(|ev| ev.id == *id && !ev.status.is_done())
                    });
                    let target = target.or_else(|| {
                        self.tool_events
                            .iter()
                            .rposition(|ev| !ev.status.is_done() && ev.name == "execute")
                    });
                    if let Some(index) = target {
                        let ev = &mut self.tool_events[index];
                        // Merge, never replace: progress publications carry
                        // fresh call rows/files over prior metadata (inner
                        // `toolCalls` from started calls must survive).
                        match (&mut ev.metadata, metadata) {
                            (Some(Value::Object(existing)), Value::Object(progress)) => {
                                for (key, value) in progress.iter() {
                                    existing.insert(key.clone(), value.clone());
                                }
                            }
                            (slot, progress) => *slot = Some(progress.clone()),
                        }
                        let id = ev.id.clone();
                        self.sync_tool(&id);
                    }
                }
            }
            "end" => {
                self.retry = None;
                rate.ema = 0.0;
            }
            "tool_started" => {
                self.retry = None;
                // Follows upstream `session.tool.called`: the part already
                // exists as `Pending` (input streaming); a duplicate call is
                // a defect server-side, so an existing running/pending call
                // with the same id is reused rather than duplicated.
                let name = delta.tool.clone().unwrap_or_else(|| "tool".to_string());
                let existing_id = delta.id.clone().and_then(|id| {
                    self.tool_events
                        .iter()
                        .find(|ev| ev.id == id && ev.name == name)
                        .map(|ev| ev.id.clone())
                });
                if let Some(id) = existing_id {
                    if let Some(ev) = self.tool_events.iter_mut().find(|ev| ev.id == id) {
                        ev.status = ToolStatus::Running;
                        if ev.args.is_none() {
                            ev.args = delta.args.clone();
                        }
                    }
                } else {
                    let id = delta.id.clone().unwrap_or_else(|| next_tool_id(now));
                    // A call whose input is still streaming (no args yet and
                    // no known name beyond the placeholder) starts `Pending`;
                    // once args arrive it is `Running`. Stark's live frames
                    // usually carry both, so this is the honest minimum.
                    let status = if delta.args.is_none() {
                        ToolStatus::Pending
                    } else {
                        ToolStatus::Running
                    };
                    self.push_tool(LiveToolEvent {
                        id,
                        name,
                        args: delta.args.clone(),
                        status,
                        ok: None,
                        ms: None,
                        preview: None,
                        agent: delta.agent.clone(),
                        children: Vec::new(),
                        child_session: delta.child_session.clone(),
                        background_status: delta.background_status.clone(),
                        metadata: delta.metadata.clone(),
                    });
                }
            }
            "tool_finished" => {
                self.retry = None;
                let name = delta.tool.clone().unwrap_or_else(|| "tool".to_string());
                // Terminal settle only from a live call (`Pending|Running`),
                // matching `message-updater`: success requires `running`,
                // failure requires `streaming|running`. A late finish for
                // an already-settled call is dropped, never double-applied.
                let open = delta.id.as_ref().and_then(|id| {
                    self.tool_events
                        .iter()
                        .rposition(|ev| ev.id == *id && !ev.status.is_done())
                });
                let open = open.or_else(|| {
                    self.tool_events
                        .iter()
                        .rposition(|ev| ev.status.is_running() && ev.name == name)
                });
                let terminal = match delta.ok {
                    Some(false) => ToolStatus::Error,
                    _ => ToolStatus::Completed,
                };
                if let Some(index) = open {
                    let children = if delta.children.is_empty() {
                        legacy_child_refs(&delta.text)
                    } else {
                        delta.children.clone()
                    };
                    let ev = &mut self.tool_events[index];
                    ev.status = terminal;
                    ev.ok = delta.ok;
                    ev.ms = delta.ms;
                    ev.preview = Some(delta.text.clone())
                        .filter(|s| !s.is_empty())
                        .or_else(|| delta.preview.clone().filter(|s| !s.is_empty()));
                    ev.children = children;
                    if ev.agent.is_none() {
                        ev.agent = delta.agent.clone();
                    }
                    if ev.child_session.is_none() {
                        ev.child_session = delta.child_session.clone();
                    }
                    ev.background_status = delta.background_status.clone();
                    if delta.metadata.is_some() {
                        ev.metadata = delta.metadata.clone();
                    }
                    let id = ev.id.clone();
                    self.sync_tool(&id);
                } else {
                    // Finish without a recorded start (mirror attach,
                    // reconnect): keep it.
                    let children = if delta.children.is_empty() {
                        legacy_child_refs(&delta.text)
                    } else {
                        delta.children.clone()
                    };
                    self.push_tool(LiveToolEvent {
                        id: delta.id.clone().unwrap_or_else(|| next_tool_id(now)),
                        name,
                        args: delta.args.clone(),
                        status: terminal,
                        ok: delta.ok,
                        ms: delta.ms,
                        preview: Some(delta.text.clone())
                            .filter(|s| !s.is_empty())
                            .or_else(|| delta.preview.clone().filter(|s| !s.is_empty())),
                        agent: delta.agent.clone(),
                        children,
                        child_session: delta.child_session.clone(),
                        background_status: delta.background_status.clone(),
                        metadata: delta.metadata.clone(),
                    });
                }
            }
            _ => {}
        }
        if let Some(agent) = &delta.agent {
            self.agent = agent.clone();
        }
        rate.rounded()
    }
}

#[derive(Clone, Copy)]
enum SegmentKind {
    Reasoning,
    Text,
}

static TOOL_SEQ: AtomicU64 = AtomicU64::new(0);

fn next_tool_id(now: u64) -> String {
    let seq = TOOL_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    format!("{now}-{seq}")
}

/// `_{0,2}\s*Reconnecting\s*\(\s*(\d+)\s*\/\s*(\d+)\s*\)\s*[.…]*\s*_{0,2}`
/// case-insensitive. Returns the last match and the cleaned text.
pub fn extract_retry_notices(text: &str, now: u64) -> (Option<RetryNotice>, String) {
    if !text.to_ascii_lowercase().contains("reconnecting") {
        return (None, text.to_string());
    }
    let lower = text.to_ascii_lowercase();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut retry = None;
    let mut search = 0;
    while let Some(rel) = lower[search..].find("reconnecting") {
        let word_start = search + rel;
        let word_end = word_start + "reconnecting".len();
        // JS `_{0,2}\s*` starts at the whitespace run directly before the
        // word, then at up to two underscores before that run — never at
        // whitespace preceding those underscores.
        let mut start = word_start;
        while start > 0 {
            let b = text.as_bytes()[start - 1];
            if b == b' ' || b == b'\t' {
                start -= 1;
            } else {
                break;
            }
        }
        let mut underscores = 0;
        while start > 0 && text.as_bytes()[start - 1] == b'_' && underscores < 2 {
            start -= 1;
            underscores += 1;
        }
        // Forward: whitespace, '(' digits '/' digits ')'.
        let bytes = text.as_bytes();
        let mut i = word_end;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'(' {
            search = word_end;
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let attempt_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == attempt_start {
            search = word_end;
            continue;
        }
        let attempt: u64 = text[attempt_start..i].parse().unwrap_or(0);
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'/' {
            search = word_end;
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let max_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == max_start {
            search = word_end;
            continue;
        }
        let max: u64 = text[max_start..i].parse().unwrap_or(1);
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b')' {
            search = word_end;
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        while i < bytes.len() && (bytes[i] == b'.' || text[i..].starts_with('…')) {
            i += if text[i..].starts_with('…') {
                '…'.len_utf8()
            } else {
                1
            };
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut underscores = 0;
        while i < bytes.len() && bytes[i] == b'_' && underscores < 2 {
            i += 1;
            underscores += 1;
        }
        ranges.push((start, i));
        retry = Some(RetryNotice {
            attempt,
            max,
            at: now,
        });
        search = i.max(word_end);
    }
    if ranges.is_empty() {
        return (None, text.to_string());
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, end) in ranges {
        out.push_str(&text[cursor..start]);
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    // `[ \t]+\n` → `\n`, then collapse 3+ newlines, trim.
    let out = out
        .split('\n')
        .map(|line| line.trim_end_matches([' ', '\t']))
        .collect::<Vec<_>>()
        .join("\n");
    let out = collapse_newlines(&out, 2);
    (retry, out.trim().to_string())
}

/// Collapse runs of more than `max` newline characters into `max`.
pub fn collapse_newlines(text: &str, max: usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = 0;
    for ch in text.chars() {
        if ch == '\n' {
            run += 1;
            if run <= max {
                out.push(ch);
            }
        } else {
            run = 0;
            out.push(ch);
        }
    }
    out
}

/// `legacyChildRefs`: child refs embedded in a finished tool's preview.
pub fn legacy_child_refs(text: &str) -> Vec<ChildRef> {
    let mut refs = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("- ") {
            let chat_at = rest.find("(chat:");
            let chat_end = chat_at.and_then(|at| rest[at..].find(')'));
            if let (Some(chat_at), Some(chat_end)) = (chat_at, chat_end) {
                let chat_id = rest[chat_at + 6..chat_at + chat_end].trim();
                if !chat_id.is_empty() {
                    let before = rest[..chat_at].trim();
                    let parts: Vec<&str> = before.split('·').map(str::trim).collect();
                    if parts.len() >= 3 && parts[0].starts_with("del-") {
                        refs.push(ChildRef {
                            chat_id: chat_id.to_string(),
                            job_id: Some(parts[0].to_string()),
                            agent_name: Some(parts[1].to_string()),
                            label: Some(parts[2].to_string()),
                            workspace_id: None,
                        });
                        continue;
                    }
                }
            }
        }
        if let Some(rest) = trimmed.strip_prefix("[SPAWNED]") {
            let mut chat = String::new();
            let mut name = String::new();
            for part in rest.split(';') {
                let part = part.trim();
                if let Some(v) = part.strip_prefix("child=") {
                    chat = v.trim().to_string();
                } else if let Some(v) = part.strip_prefix("name=") {
                    name = v.trim().to_string();
                }
            }
            if !chat.is_empty() {
                refs.push(ChildRef {
                    chat_id: chat,
                    agent_name: Some(name.clone()).filter(|s| !s.is_empty()),
                    label: Some(name).filter(|s| !s.is_empty()),
                    ..ChildRef::default()
                });
            }
        }
    }
    refs
}

/// Serialize one segment back to the persisted `liveTimeline` shape.
#[cfg(test)]
pub fn segment_to_json(segment: &StreamSegment) -> Value {
    match segment {
        StreamSegment::Reasoning { text, agent, ms } => {
            let mut v = json!({"type": "reasoning", "text": text});
            if let Some(agent) = agent {
                v["agent"] = json!(agent);
            }
            if let Some(ms) = ms {
                v["ms"] = json!(ms);
            }
            v
        }
        StreamSegment::Text { text, agent } => {
            let mut v = json!({"type": "text", "text": text});
            if let Some(agent) = agent {
                v["agent"] = json!(agent);
            }
            v
        }
        StreamSegment::Tool { ev } => {
            let mut event = json!({
                "id": ev.id,
                "name": ev.name,
                // Wire vocabulary follows `parse.rs:63-66`, not the legacy
                // running/done pair: replays parse back identically.
                "status": ev.status.wire(),
            });
            if let Some(args) = &ev.args {
                event["args"] = json!(args);
            }
            if let Some(ok) = ev.ok {
                event["ok"] = json!(ok);
            }
            if let Some(ms) = ev.ms {
                event["ms"] = json!(ms);
            }
            if let Some(preview) = &ev.preview {
                event["preview"] = json!(preview);
            }
            if let Some(agent) = &ev.agent {
                event["agent"] = json!(agent);
            }
            if let Some(metadata) = &ev.metadata {
                event["metadata"] = metadata.clone();
            }
            if let Some(child_session) = &ev.child_session {
                event["child_session"] = json!(child_session);
            }
            if let Some(background_status) = &ev.background_status {
                event["background_status"] = json!(background_status);
            }
            if !ev.children.is_empty() {
                event["children"] = Value::Array(
                    ev.children
                        .iter()
                        .map(|child| {
                            let mut c = json!({"chatId": child.chat_id});
                            if let Some(v) = &child.job_id {
                                c["jobId"] = json!(v);
                            }
                            if let Some(v) = &child.agent_name {
                                c["agentName"] = json!(v);
                            }
                            if let Some(v) = &child.label {
                                c["label"] = json!(v);
                            }
                            if let Some(v) = &child.workspace_id {
                                c["workspaceId"] = json!(v);
                            }
                            c
                        })
                        .collect(),
                );
            }
            json!({"type": "tool", "ev": event})
        }
    }
}

/// Parse a persisted `liveTimeline` array. Unknown entries are skipped.
pub fn parse_segments(v: &Value) -> Vec<StreamSegment> {
    let Some(rows) = v.as_array() else {
        return Vec::new();
    };
    let mut segments = Vec::new();
    for row in rows {
        match row.get("type").and_then(Value::as_str) {
            Some("reasoning") | Some("text") => {
                let text = row
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if text.is_empty() {
                    continue;
                }
                let agent = row
                    .get("agent")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                segments.push(
                    if row.get("type").and_then(Value::as_str) == Some("reasoning") {
                        StreamSegment::Reasoning {
                            text,
                            agent,
                            ms: row.get("ms").and_then(Value::as_u64),
                        }
                    } else {
                        StreamSegment::Text { text, agent }
                    },
                );
            }
            Some("tool") => {
                let Some(ev) = row.get("ev") else { continue };
                let Some(name) = ev.get("name").and_then(Value::as_str) else {
                    continue;
                };
                // Wire vocabulary (`ToolStatus::wire`): pending/running/
                // completed/error must round-trip — collapsing error to
                // completed flipped failed tools to successes on reload.
                let status = match ev.get("status").and_then(Value::as_str) {
                    Some("pending") => ToolStatus::Pending,
                    Some("running") => ToolStatus::Running,
                    Some("error") => ToolStatus::Error,
                    _ => ToolStatus::Completed,
                };
                let children = ev
                    .get("children")
                    .and_then(Value::as_array)
                    .map(|rows| rows.iter().filter_map(parse_child).collect())
                    .unwrap_or_default();
                segments.push(StreamSegment::Tool {
                    ev: Box::new(LiveToolEvent {
                        id: ev
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        name: name.to_string(),
                        args: ev
                            .get("args")
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        status,
                        ok: ev.get("ok").and_then(Value::as_bool),
                        ms: ev.get("ms").and_then(Value::as_u64),
                        preview: ev
                            .get("preview")
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        agent: ev
                            .get("agent")
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        children,
                        child_session: ev
                            .get("child_session")
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        background_status: ev
                            .get("background_status")
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        metadata: ev.get("metadata").cloned(),
                    }),
                });
            }
            _ => {}
        }
    }
    segments
}

/// Parse persisted `metadata.steps` (`TraceStep[]`). Only the fields the
/// chats surfaces consume.
pub fn parse_steps(v: &Value) -> Vec<TraceStep> {
    let Some(rows) = v.as_array() else {
        return Vec::new();
    };
    rows.iter()
        .map(|row| {
            let opt = |key: &str| {
                row.get(key)
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .filter(|s| !s.is_empty())
            };
            TraceStep {
                id: opt("id").unwrap_or_default(),
                kind: opt("type").unwrap_or_default(),
                agent: opt("agent").unwrap_or_default(),
                title: opt("title").unwrap_or_default(),
                content: opt("content").unwrap_or_default(),
                tool_name: opt("toolName").or_else(|| opt("tool")).unwrap_or_default(),
                child_id: opt("childId"),
                label: opt("label"),
                child_name: opt("childName"),
                child_workspace: opt("childWorkspace"),
                is_error: row.get("isError").and_then(Value::as_bool).unwrap_or(false),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delta(kind: &str, text: &str) -> Delta {
        Delta {
            kind: kind.to_string(),
            text: text.to_string(),
            ..Delta::default()
        }
    }

    #[test]
    fn merges_adjacent_text_and_reasoning() {
        let mut acc = StreamAccum::default();
        let mut rate = RateAccum::default();
        acc.apply(&mut rate, &delta("text", "hel"), 1);
        acc.apply(&mut rate, &delta("text", "lo"), 2);
        acc.apply(&mut rate, &delta("text", " there"), 3);
        assert_eq!(acc.text, "hello there");
        assert_eq!(acc.segments.len(), 1);
        assert_eq!(acc.segments[0].text_of(), Some("hello there"));
    }

    #[test]
    fn retry_notice_is_extracted_not_rendered() {
        let mut acc = StreamAccum::default();
        let mut rate = RateAccum::default();
        // Notices arrive as their own delta; only the notice is removed.
        acc.apply(&mut rate, &delta("text", "_Reconnecting (2/5)…_"), 10);
        assert_eq!(acc.text, "");
        assert_eq!(acc.retry.as_ref().unwrap().attempt, 2);
        assert_eq!(acc.retry.as_ref().unwrap().max, 5);
        // Real output means the stream reconnected.
        acc.apply(&mut rate, &delta("text", "ok"), 20);
        assert_eq!(acc.text, "ok");
        assert!(acc.retry.is_none());
        // Text mixed with a notice still strips the notice.
        let (retry, rest) = extract_retry_notices("before _Reconnecting (2/5)…_ after", 1);
        assert!(retry.is_some());
        assert_eq!(rest, "before  after");
    }

    #[test]
    fn tool_finish_updates_the_segment_too() {
        let mut acc = StreamAccum::default();
        let mut rate = RateAccum::default();
        acc.apply(
            &mut rate,
            &Delta {
                kind: "tool_started".into(),
                tool: Some("grep".into()),
                args: Some("{\"pattern\":\"x\"}".into()),
                ..Delta::default()
            },
            1,
        );
        acc.apply(
            &mut rate,
            &Delta {
                kind: "tool_finished".into(),
                tool: Some("grep".into()),
                ok: Some(false),
                ms: Some(12),
                text: "Error: nope".into(),
                ..Delta::default()
            },
            2,
        );
        assert_eq!(acc.tool_events.len(), 1);
        let ev = &acc.tool_events[0];
        // `ok:false` is a failed call: upstream `status:"error"` maps to
        // `ToolStatus::Error`, never `Completed` (`parse.rs:63-66`).
        assert_eq!(ev.status, ToolStatus::Error);
        assert_eq!(ev.ok, Some(false));
        assert_eq!(ev.ms, Some(12));
        let StreamSegment::Tool { ev: segment } = &acc.segments[0] else {
            panic!("expected tool segment");
        };
        assert_eq!(segment.status, ToolStatus::Error);
        assert_eq!(segment.preview.as_deref(), Some("Error: nope"));
    }

    #[test]
    fn finish_without_start_is_kept() {
        let mut acc = StreamAccum::default();
        let mut rate = RateAccum::default();
        acc.apply(
            &mut rate,
            &Delta {
                kind: "tool_finished".into(),
                tool: Some("read".into()),
                ok: Some(true),
                ..Delta::default()
            },
            1,
        );
        assert_eq!(acc.tool_events.len(), 1);
        assert_eq!(acc.segments.len(), 1);
        assert_eq!(acc.tool_events[0].status, ToolStatus::Completed);
    }

    #[test]
    fn caps_segments_and_tools() {
        let mut acc = StreamAccum::default();
        let mut rate = RateAccum::default();
        for i in 0..320 {
            acc.apply(
                &mut rate,
                &Delta {
                    kind: "tool_started".into(),
                    tool: Some(format!("tool-{i}")),
                    ..Delta::default()
                },
                i,
            );
        }
        assert_eq!(acc.tool_events.len(), 50);
        assert_eq!(acc.segments.len(), 300);
    }

    #[test]
    fn legacy_child_refs_parse_both_shapes() {
        let refs = legacy_child_refs(
            "- del-1 · Confucius · build the page (chat: c1)\n[SPAWNED] child=c2; name=Plato",
        );
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].chat_id, "c1");
        assert_eq!(refs[0].job_id.as_deref(), Some("del-1"));
        assert_eq!(refs[1].chat_id, "c2");
    }

    #[test]
    fn thought_duration_is_stamped_and_persisted() {
        let mut acc = StreamAccum::default();
        let mut rate = RateAccum::default();
        acc.apply(
            &mut rate,
            &Delta {
                kind: "reasoning".into(),
                text: "weigh the options".into(),
                ..Delta::default()
            },
            1_000,
        );
        acc.apply(
            &mut rate,
            &Delta {
                kind: "text".into(),
                text: "answer".into(),
                ..Delta::default()
            },
            4_250,
        );
        let StreamSegment::Reasoning { ms, .. } = &acc.segments[0] else {
            panic!("first segment is the thought");
        };
        assert_eq!(*ms, Some(3_250));
        let json = segment_to_json(&acc.segments[0]);
        assert_eq!(json["ms"], serde_json::json!(3_250));
        let persisted =
            serde_json::Value::Array(acc.segments.iter().map(segment_to_json).collect());
        assert_eq!(parse_segments(&persisted), acc.segments);
    }

    #[test]
    fn segments_round_trip() {
        let v = json!([
            {"type": "reasoning", "text": "think", "agent": "A"},
            {"type": "text", "text": "answer"},
            {"type": "tool", "ev": {"id": "1", "name": "grep", "status": "done", "ok": true, "ms": 3, "preview": "ok"}}
        ]);
        let segments = parse_segments(&v);
        assert_eq!(segments.len(), 3);
        let back = Value::Array(segments.iter().map(segment_to_json).collect());
        let again = parse_segments(&back);
        assert_eq!(segments, again);
    }

    #[test]
    fn persisted_tool_statuses_round_trip() {
        // Error/Pending must survive the persisted timeline (regression:
        // everything non-running used to collapse to Completed on reload).
        for (wire, expect) in [
            ("pending", ToolStatus::Pending),
            ("running", ToolStatus::Running),
            ("completed", ToolStatus::Completed),
            ("error", ToolStatus::Error),
        ] {
            let v = json!([{"type": "tool", "ev": {"id": "1", "name": "grep", "status": wire}}]);
            let segments = parse_segments(&v);
            let StreamSegment::Tool { ev } = &segments[0] else {
                panic!("tool segment");
            };
            assert_eq!(ev.status, expect, "{wire}");
        }
    }

    #[test]
    fn execute_inner_calls_fold_into_tool_calls() {
        let mut acc = StreamAccum::default();
        let mut rate = RateAccum::default();
        let started = |tool: &str, args: &str| Delta {
            kind: "tool_started".to_string(),
            tool: Some(tool.to_string()),
            args: Some(args.to_string()),
            ..Delta::default()
        };
        let finished = |tool: &str, text: &str| Delta {
            kind: "tool_finished".to_string(),
            tool: Some(tool.to_string()),
            text: text.to_string(),
            ok: Some(true),
            ms: Some(5),
            ..Delta::default()
        };
        acc.apply(&mut rate, &started("execute", r#"{"code":"x"}"#), 1);
        acc.apply(&mut rate, &started("read", r#"{"file_path":"a.rs"}"#), 2);
        acc.apply(&mut rate, &finished("read", "contents"), 3);
        acc.apply(&mut rate, &finished("execute", "done"), 4);
        assert_eq!(acc.segments.len(), 1, "inner call is not a sibling segment");
        let StreamSegment::Tool { ev } = &acc.segments[0] else {
            panic!("execute segment");
        };
        assert_eq!(ev.name, "execute");
        let calls = ev
            .metadata
            .as_ref()
            .and_then(|m| m.get("toolCalls"))
            .and_then(Value::as_array)
            .expect("toolCalls folded into execute metadata");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["tool"], json!("read"));
        assert_eq!(calls[0]["status"], json!("completed"));
        assert_eq!(calls[0]["output"], json!("contents"));
    }
}
