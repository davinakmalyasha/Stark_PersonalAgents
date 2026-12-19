//! Chat run event contract — command, live feed, and durable log.
//!
//! Chat run wire contract (upstream-shaped):
//! - `POST /api/chats/{chat_id}/run` returns `{accepted, chat_id, run_id,
//!   after_seq}` (202) or `already_running` (409).
//! - `GET /api/chats/{chat_id}/events` is the live-only feed; its first frame
//!   is `server.connected`.
//! - `GET /api/experimental/session/{session_id}/log?after=&follow=1` replays
//!   canonical `session.*` durable events and ends with `log.synced`.
//! - Live content uses canonical `session.*` events (`session.step.*`,
//!   `session.text.*`, `session.reasoning.*`, `session.tool.*`,
//!   `session.usage.*`, `session.compaction.*`, `session.retry.*`).
//!
//! Envelopes are data-only: `{"type":"session.text.delta","data":{...}}`.
//! Recorded legacy `delta` streams still replay through the same parser for
//! old fixtures, but the live backend no longer emits them.
//!
//! The event fold lives in [`crate::stream_accum`]; this module routes frames
//! and owns the live row's lifecycle.

use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::Value;

use crate::chats::ChatAttachment;
use crate::rune_transcript::{RowData, RuneTranscriptState};
use crate::stream_accum::{Delta, RunUsage, StreamAccum};

/// Command body for `POST /api/chats/{chat_id}/run`. The chat id lives in the
/// path, never in the body.
#[derive(Debug, Clone)]
pub struct RunRequest {
    pub prompt: String,
    pub model: String,
    pub temperature: f64,
    pub workspace_path: String,
    pub workspace_id: String,
    /// Uploaded/restored files (`attachments` in the command body).
    pub attachments: Vec<ChatAttachment>,
    /// Idempotency key. The same value across a retry makes the server replay
    /// the original admission instead of starting a second run.
    pub command_id: String,
    /// The inbox/user-message id. The server uses it as the durable row id and
    /// the eventual message id, so a receipt lookup can prove delivery.
    pub id: String,
    /// Inbox delivery: `steer` joins the running turn at the next step
    /// boundary, `queue` waits for the turn to finish.
    /// Follows `vendor/opencode` `session/inbox.ts` (`Delivery`) and
    /// `vendor/opencode/packages/desktop` `apps/desktop/src/session/inbox/send.rs:218-220`.
    /// Stark-owned multi-agent/island/cloud/group concepts never change this.
    pub delivery: String,
}

/// How the user asked to submit the composer.
/// Follows `vendor/opencode/packages/desktop/.../session/inbox/send.rs:9-22`.
/// `Alternate`/`QueueFirst`/`InPlace` are wired incrementally; `Default` is the
/// only producer today, the rest are the byte-identical target for Mod/Alt+Enter.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SubmitMode {
    #[default]
    Default,
    /// Mod+Enter: flips Steer/Queue, or steers the first queued prompt when
    /// the composer is empty.
    Alternate,
    /// Alt+Enter: queues at the front while busy, without steering.
    QueueFirst,
    /// Ctrl+Enter / Shift+Click: submits without scrolling to bottom.
    InPlace,
}

impl RunRequest {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "prompt": self.prompt,
            "model": self.model,
            "temperature": self.temperature,
            "workspace_path": self.workspace_path,
            "workspace_id": self.workspace_id,
            "attachments": self.attachments.iter().map(ChatAttachment::to_json).collect::<Vec<_>>(),
            "command_id": self.command_id,
            "id": self.id,
            "delivery": if self.delivery.is_empty() { "steer" } else { self.delivery.as_str() },
        })
    }
}

/// Mint one id for a send action. It is stable for the request object; a new
/// send mints a new id.
pub fn next_command_id() -> String {
    static SEQUENCE: AtomicUsize = AtomicUsize::new(1);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("cmd_{:x}_{:x}", crate::clock::now_millis(), sequence)
}

/// The prompt/message id, separate from the idempotency key (OpenCode's inbox
/// item id is the eventual message id).
pub fn next_message_id() -> String {
    static SEQUENCE: AtomicUsize = AtomicUsize::new(1);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("msg_{:x}_{:x}", crate::clock::now_millis(), sequence)
}

/// One dispatched SSE frame.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SseFrame {
    pub event: String,
    pub data: Value,
    /// Durable rollout ordinal or control watermark. Never a live `evt_` id.
    pub seq: Option<u64>,
}

impl SseFrame {
    pub fn new(event: impl Into<String>, data: Value) -> Self {
        Self {
            event: event.into(),
            data,
            seq: None,
        }
    }

    pub fn with_seq(mut self, seq: Option<u64>) -> Self {
        self.seq = seq;
        self
    }
}

/// Map one durable log event to the UI's snapshot form.
///
/// Durable `delta` frames are completed item snapshots, not token deltas.
/// User/system rows are part of the transcript, not assistant text. Usage is
/// skipped because `/api/state` already carries the run totals; replaying the
/// usage deltas would double-count Rune's dock totals.
pub(crate) fn durable_ui_frame(frame: SseFrame) -> Option<SseFrame> {
    // Canonical durable session events (`/api/experimental/session/:id/log`)
    // flow through the same fold as live `session.*` frames.
    if frame.event.starts_with("session.") {
        return Some(frame);
    }
    if frame.event != "delta" {
        return None;
    }
    let role = frame.data.get("role").and_then(Value::as_str).unwrap_or("");
    if !role.is_empty() && role != "assistant" {
        return None;
    }
    let kind = frame.data.get("kind").and_then(Value::as_str)?.to_string();
    if kind == "usage" {
        return None;
    }
    let mut data = frame.data;
    match kind.as_str() {
        "text" => data["kind"] = Value::String("text_snapshot".to_string()),
        "reasoning" => data["kind"] = Value::String("reasoning_snapshot".to_string()),
        "tool_finished" if data.get("text").is_none() => {
            if let Some(preview) = data.get("preview").and_then(Value::as_str) {
                data["text"] = Value::String(preview.to_string());
            }
        }
        _ => {}
    }
    Some(SseFrame::new("delta", data).with_seq(frame.seq))
}

/// Parse an SSE byte stream into frames. Tolerates a missing trailing blank
/// line and skips undecodable `data:` lines. Implemented over
/// [`crate::transport::SseDecoder`] so streaming and recorded replay share
/// framing rules.
pub fn parse_sse_stream(text: &str) -> Vec<SseFrame> {
    let mut decoder = crate::transport::SseDecoder::new();
    let mut out = Vec::new();
    decoder.push(text.as_bytes(), &mut out);
    decoder.finish(&mut out);
    out
}

/// Frames without an `event:` line: `done`/`error` payloads and `AppState`
/// snapshots (anything with `active_node`/`state_version`) are classified.
pub(crate) fn infer_event(data: &Value) -> String {
    if data.get("status").is_some() {
        "done".to_string()
    } else if data.get("error").is_some() && data.get("active_node").is_none() {
        "error".to_string()
    } else {
        "state".to_string()
    }
}

/// Streaming agent row key (mirrors `live-agent-run` in `App.tsx`).
pub const LIVE_ROW_KEY: &str = "live-agent";

fn live_row(state: &mut RuneTranscriptState) -> &mut RowData {
    if !state
        .rows
        .last()
        .is_some_and(|row| row.key == LIVE_ROW_KEY && row.accum.is_some())
    {
        state.rows.push(RowData {
            key: LIVE_ROW_KEY.to_string(),
            role: "agent",
            at: crate::rune_transcript::now_iso(),
            duration: "active".to_string(),
            agent_name: "Stark".to_string(),
            is_streaming: true,
            accum: Some(StreamAccum::default()),
            ..RowData::default()
        });
    }
    let row = state.rows.last_mut().expect("live row just ensured");
    if row.accum.is_none() {
        row.accum = Some(StreamAccum::default());
        row.is_streaming = true;
        row.duration = "active".to_string();
    }
    row
}

fn live_accum(state: &mut RuneTranscriptState) -> &mut StreamAccum {
    live_row(state)
        .accum
        .as_mut()
        .expect("live accumulator ensured")
}

/// Refresh the row's mirrored live-state fields after a fold. The row owns
/// The accumulator; these copies are only for cheap rendering/tests.
fn sync_live(row: &mut RowData) {
    let Some(acc) = &row.accum else { return };
    row.retry = acc.retry.clone();
    row.live_status = acc.status.clone();
    if !acc.agent.is_empty() {
        row.agent_name = acc.agent.clone();
    }
    // Canonical step model (gap 9): stamp it where the bridge reads settled
    // row models (`metadata.model`), so footers name the running model
    // after reload too.
    if let Some(model) = &acc.model {
        if !row.metadata.is_object() {
            row.metadata = serde_json::json!({});
        }
        row.metadata["model"] = model.clone();
    }
}

fn update_state_usage(state: &mut RuneTranscriptState, old: &RunUsage, new: &RunUsage) {
    if old == new {
        return;
    }
    state.usage.input = state
        .usage
        .input
        .saturating_sub(old.input)
        .saturating_add(new.input);
    state.usage.output = state
        .usage
        .output
        .saturating_sub(old.output)
        .saturating_add(new.output);
    state.usage.cache_hit = state
        .usage
        .cache_hit
        .saturating_sub(old.cache_hit)
        .saturating_add(new.cache_hit);
    state.usage.cost = (state.usage.cost - old.cost).max(0.0) + new.cost;
    let input = new.input.saturating_sub(old.input);
    let output = new.output.saturating_sub(old.output);
    let hits = new.cache_hit.saturating_sub(old.cache_hit);
    let cost = (new.cost - old.cost).max(0.0);
    if input > 0 || output > 0 || hits > 0 || cost > 0.0 {
        state.usage.calls.push(crate::rune_transcript::UsageCall {
            agent: "chat".to_string(),
            model: state.model.clone(),
            input,
            output,
            hits,
            misses: input.saturating_sub(hits),
            cost,
            at: crate::rune_transcript::now_iso(),
        });
    }
    if state.usage.active == 0 {
        state.usage.active = new.input;
    }
}

fn note_text_rate(acc: &mut StreamAccum, chars: usize, now: u64) {
    if chars == 0 {
        return;
    }
    let mut rate = std::mem::take(&mut acc.rate);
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
    acc.rate = rate;
}

/// Apply one frame to the transcript. Returns a short human status for tests.
pub fn apply_frame(state: &mut RuneTranscriptState, frame: &SseFrame) -> &'static str {
    match frame.event.as_str() {
        // Internal frame from the chat-create step. The real id replaces the
        // locally minted one before the run command starts.
        "chat" => {
            let id = frame
                .data
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim();
            if !id.is_empty() {
                state.chat_id = id.to_string();
                state.chat_ready = true;
                // A draft card created from the map rides a `local:*` key;
                // The shell renames it once this real id exists. Harmless for
                // already-real chats (the rekey checks the key prefix).
                let workspace = frame
                    .data
                    .get("workspace_id")
                    .and_then(Value::as_str)
                    .filter(|w| !w.is_empty())
                    .unwrap_or(&state.workspace_id)
                    .to_string();
                state.pending_rekey = Some((workspace, id.to_string()));
                // The reference UI refreshes the sidebar right after creating a chat.
                state.refresh_list = true;
            }
            if let Some(workspace) = frame.data.get("workspace_id").and_then(Value::as_str) {
                if !workspace.is_empty() {
                    state.workspace_id = workspace.to_string();
                }
            }
            "chat"
        }
        // Control frames belong to the transport/recovery loop. They are not
        // transcript rows; ignoring them keeps recorded replays harmless.
        "server.connected" => "connected",
        "log.synced" => "synced",
        "delta" => {
            // Late frames after the terminal event must not resurrect a
            // finished live row (the reference UI's `settled` runs no further UI work).
            if !state.live {
                return "ignored";
            }
            let kind = frame.data.get("kind").and_then(Value::as_str).unwrap_or("");
            if kind == "reset" {
                if let Some(row) = state.rows.last_mut() {
                    if let Some(acc) = row.accum.as_mut() {
                        acc.reset();
                    }
                    sync_live(row);
                }
                return "reset";
            }
            if kind == "text_snapshot" || kind == "reasoning_snapshot" {
                let delta = Delta::from_value(&frame.data);
                if let Some(acc) = state.rows.last_mut().and_then(|row| row.accum.as_mut()) {
                    acc.apply_snapshot(&delta);
                }
                if let Some(row) = state.rows.last_mut() {
                    sync_live(row);
                }
                return "snapshot";
            }
            if kind == "usage" {
                let u64_of = |key: &str| frame.data.get(key).and_then(Value::as_u64).unwrap_or(0);
                let input = u64_of("input");
                let output = u64_of("output");
                let hits = {
                    let hits = u64_of("cached_tokens");
                    if hits > 0 {
                        hits
                    } else {
                        u64_of("cached")
                    }
                };
                let cost = frame
                    .data
                    .get("cost")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                {
                    let acc = live_accum(state);
                    acc.usage.add(input, output, hits, cost);
                }
                let u = &mut state.usage;
                u.input += input;
                u.output += output;
                u.cache_hit += hits;
                u.cost += cost;
                u.active = input;
                u.calls.push(crate::rune_transcript::UsageCall {
                    agent: "chat".to_string(),
                    model: state.model.clone(),
                    input,
                    output,
                    hits,
                    misses: input.saturating_sub(hits),
                    cost,
                    at: crate::rune_transcript::now_iso(),
                });
                state.live = true;
                if let Some(row) = state.rows.last_mut() {
                    sync_live(row);
                }
                return "metered";
            }
            let delta = Delta::from_value(&frame.data);
            {
                let acc = live_accum(state);
                let mut rate = std::mem::take(&mut acc.rate);
                acc.apply(&mut rate, &delta, crate::clock::now_millis());
                acc.rate = rate;
            }
            if let Some(row) = state.rows.last_mut() {
                sync_live(row);
            }
            state.live = true;
            match kind {
                "text" | "reasoning" => "streaming",
                "tool_started" | "tool_finished" => "tool",
                "status" => "status",
                "end" => "end",
                _ => "ignored",
            }
        }
        "state" => {
            if !state.live {
                return "ignored";
            }
            let mut usage_change: Option<(RunUsage, RunUsage)> = None;
            {
                let acc = live_accum(state);
                if let Some(report) = frame
                    .data
                    .get("outputs")
                    .and_then(|v| v.get("agent_report"))
                    .and_then(Value::as_str)
                {
                    acc.report = report.to_string();
                }
                if let Some(usage) = frame.data.get("token_usage") {
                    let old = acc.usage.clone();
                    let new = RunUsage::from_json(usage);
                    acc.usage_json = Some(usage.clone());
                    acc.usage = new.clone();
                    usage_change = Some((old, new));
                }
                if let Some(artifacts) = frame.data.get("artifacts") {
                    acc.artifacts = Some(artifacts.clone());
                }
                if let Some(error) = frame.data.get("error").and_then(Value::as_str) {
                    acc.state_error = Some(error.to_string());
                }
            }
            if let Some((old, new)) = usage_change {
                update_state_usage(state, &old, &new);
            }
            if let Some(error) = frame.data.get("error").and_then(Value::as_str) {
                crate::rune_transcript::finalize_run(state, Some(error.to_string()), false);
                return "failed";
            }
            if let Some(row) = state.rows.last_mut() {
                sync_live(row);
            }
            state.live = true;
            "state"
        }
        "done" => {
            // Abort already persisted the partial; wait for the backend's
            // marker, then refresh history once.
            if state.aborting {
                state.live = false;
                state.aborting = false;
                state.refresh_chat = Some((state.workspace_id.clone(), state.chat_id.clone()));
                return "done";
            }
            if frame.data.get("status").and_then(Value::as_str) == Some("error") {
                let message = frame
                    .data
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("The agent pipeline failed.")
                    .to_string();
                crate::rune_transcript::finalize_run(state, Some(message), false);
                return "failed";
            }
            crate::rune_transcript::finalize_run(state, None, false);
            "done"
        }
        "error" => {
            if state.aborting {
                state.live = false;
                state.aborting = false;
                state.refresh_chat = Some((state.workspace_id.clone(), state.chat_id.clone()));
                return "failed";
            }
            let msg = frame
                .data
                .get("message")
                .or_else(|| frame.data.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("The agent pipeline failed.");
            // A locked server (HTTP 401) is not a dead backend: it wants
            // pairing (`PairingGate.tsx`, same status).
            let msg = if crate::transport::is_locked_error(msg) {
                "Server locked (401): approve this device from the desktop host, then retry."
            } else {
                msg
            };
            crate::rune_transcript::finalize_run(state, Some(msg.to_string()), false);
            "failed"
        }
        // Canonical upstream session events (`session.*`) are the live
        // content channel. The fold is idempotent by assistant message/part
        // ids, so durable log replay after a reconnect updates the same live
        // row instead of duplicating it.
        "session.step.started" => {
            if !state.live {
                return "ignored";
            }
            let step_id = frame
                .data
                .get("assistantMessageID")
                .and_then(Value::as_str)
                .unwrap_or("");
            let model = frame.data.get("model").cloned();
            let agent = frame
                .data
                .get("agent")
                .and_then(Value::as_str)
                .map(str::to_string);
            live_accum(state).canonical_step_started(step_id, model, agent);
            if let Some(row) = state.rows.last_mut() {
                sync_live(row);
            }
            "step"
        }
        "session.text.started" | "session.reasoning.started" => {
            if !state.live {
                return "ignored";
            }
            let is_reasoning = frame.event == "session.reasoning.started";
            let step_id = frame
                .data
                .get("assistantMessageID")
                .and_then(Value::as_str)
                .unwrap_or("");
            let ordinal = frame
                .data
                .get("ordinal")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            live_accum(state).canonical_part_started(
                step_id,
                is_reasoning,
                ordinal,
                crate::clock::now_millis(),
            );
            if let Some(row) = state.rows.last_mut() {
                sync_live(row);
            }
            "streaming"
        }
        "session.text.delta" | "session.reasoning.delta" => {
            if !state.live {
                return "ignored";
            }
            let is_reasoning = frame.event == "session.reasoning.delta";
            let step_id = frame
                .data
                .get("assistantMessageID")
                .and_then(Value::as_str)
                .unwrap_or("");
            let ordinal = frame
                .data
                .get("ordinal")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let delta = frame
                .data
                .get("delta")
                .and_then(Value::as_str)
                .unwrap_or("");
            let now = crate::clock::now_millis();
            let acc = live_accum(state);
            acc.canonical_part_delta(step_id, is_reasoning, ordinal, delta, now);
            if !is_reasoning {
                note_text_rate(acc, delta.chars().count(), now);
            }
            if let Some(row) = state.rows.last_mut() {
                sync_live(row);
            }
            "streaming"
        }
        "session.text.ended" | "session.reasoning.ended" => {
            if !state.live {
                return "ignored";
            }
            let is_reasoning = frame.event == "session.reasoning.ended";
            let step_id = frame
                .data
                .get("assistantMessageID")
                .and_then(Value::as_str)
                .unwrap_or("");
            let ordinal = frame
                .data
                .get("ordinal")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let text = frame.data.get("text").and_then(Value::as_str).unwrap_or("");
            live_accum(state).canonical_part_ended(
                step_id,
                is_reasoning,
                ordinal,
                text,
                crate::clock::now_millis(),
            );
            if let Some(row) = state.rows.last_mut() {
                sync_live(row);
            }
            "streaming"
        }
        "session.tool.input.started" => {
            if !state.live {
                return "ignored";
            }
            let id = frame.data.get("id").and_then(Value::as_str).unwrap_or("");
            let name = frame
                .data
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("tool");
            live_accum(state).canonical_tool_input_started(id, name);
            if let Some(row) = state.rows.last_mut() {
                sync_live(row);
            }
            "tool"
        }
        "session.tool.input.delta" => {
            if !state.live {
                return "ignored";
            }
            let id = frame.data.get("id").and_then(Value::as_str).unwrap_or("");
            let delta = frame
                .data
                .get("delta")
                .and_then(Value::as_str)
                .unwrap_or("");
            live_accum(state).canonical_tool_input_delta(id, delta);
            if let Some(row) = state.rows.last_mut() {
                sync_live(row);
            }
            "tool"
        }
        "session.tool.input.ended" => {
            if !state.live {
                return "ignored";
            }
            let id = frame.data.get("id").and_then(Value::as_str).unwrap_or("");
            let text = frame.data.get("text").and_then(Value::as_str).unwrap_or("");
            live_accum(state).canonical_tool_input_ended(id, text);
            if let Some(row) = state.rows.last_mut() {
                sync_live(row);
            }
            "tool"
        }
        "session.tool.called" => {
            if !state.live {
                return "ignored";
            }
            let id = frame.data.get("id").and_then(Value::as_str).unwrap_or("");
            let input = frame.data.get("input").cloned().unwrap_or(Value::Null);
            live_accum(state).canonical_tool_called(id, &input);
            if let Some(row) = state.rows.last_mut() {
                sync_live(row);
            }
            "tool"
        }
        "session.tool.progress" => {
            if !state.live {
                return "ignored";
            }
            let id = frame.data.get("id").and_then(Value::as_str).unwrap_or("");
            let name = frame.data.get("name").and_then(Value::as_str).unwrap_or("");
            let metadata = frame.data.get("metadata").cloned().unwrap_or(Value::Null);
            live_accum(state).canonical_tool_progress(id, name, &metadata);
            if let Some(row) = state.rows.last_mut() {
                sync_live(row);
            }
            "tool"
        }
        "session.tool.success" | "session.tool.failed" => {
            if !state.live {
                return "ignored";
            }
            let ok = frame.event == "session.tool.success";
            let call_id = frame.data.get("id").and_then(Value::as_str).unwrap_or("");
            let full_text = if ok {
                frame
                    .data
                    .get("content")
                    .and_then(Value::as_array)
                    .map(|parts| {
                        parts
                            .iter()
                            .filter_map(|p| p.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("")
                    })
                    .unwrap_or_default()
            } else {
                frame
                    .data
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            };
            let metadata = frame.data.get("metadata").cloned();
            live_accum(state).canonical_tool_finished(call_id, ok, &full_text, metadata.as_ref());
            if let Some(row) = state.rows.last_mut() {
                sync_live(row);
            }
            "tool"
        }
        "session.step.ended" => {
            if !state.live {
                return "ignored";
            }
            if let Some(tokens) = frame.data.get("tokens") {
                let full_input = tokens.get("input").and_then(Value::as_u64).unwrap_or(0)
                    + tokens
                        .get("cache")
                        .and_then(|c| c.get("read"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                    + tokens
                        .get("cache")
                        .and_then(|c| c.get("write"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                if full_input > 0 {
                    state.usage.active = full_input;
                }
            }
            let acc = live_accum(state);
            acc.retry = None;
            if let Some(row) = state.rows.last_mut() {
                sync_live(row);
            }
            "step"
        }
        "session.retry.scheduled" => {
            if !state.live {
                return "ignored";
            }
            let attempt = frame
                .data
                .get("attempt")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let at = frame
                .data
                .get("at")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| crate::clock::now_millis() as i64);
            live_accum(state).canonical_retry_scheduled(attempt, at);
            if let Some(row) = state.rows.last_mut() {
                sync_live(row);
            }
            "status"
        }
        "session.compaction.started" | "session.compaction.ended" | "session.compaction.failed" => {
            if !state.live {
                return "ignored";
            }
            live_accum(state).canonical_compaction(&frame.event, &frame.data);
            if let Some(row) = state.rows.last_mut() {
                sync_live(row);
            }
            "status"
        }
        "session.usage.updated" => {
            if !state.live {
                return "ignored";
            }
            let cost = frame
                .data
                .get("cost")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let tokens = frame.data.get("tokens").cloned().unwrap_or(Value::Null);
            let (old, new) = {
                let acc = live_accum(state);
                let old = acc.usage.clone();
                acc.canonical_usage_updated(&tokens, cost);
                (old, acc.usage.clone())
            };
            update_state_usage(state, &old, &new);
            if let Some(row) = state.rows.last_mut() {
                sync_live(row);
            }
            "metered"
        }
        "session.step.first-token"
        | "session.step.streamed"
        | "session.step.failed"
        | "session.execution.started"
        | "session.execution.succeeded"
        | "session.execution.failed"
        | "session.execution.interrupted"
        | "session.inbox.delivered"
        | "session.inbox.enqueued"
        | "session.inbox.cancelled"
        | "session.synthetic"
        | "session.skill.activated"
        | "session.shell.started"
        | "session.shell.ended"
        | "session.renamed"
        | "turn_timing"
        | "warning"
        | "turn_started"
        | "turn_complete"
        | "turn_aborted"
        | "item_started"
        | "item_completed" => "noted",
        _ => "ignored",
    }
}

/// Replay a whole recorded stream. Returns the per-frame statuses.
pub fn replay(state: &mut RuneTranscriptState, text: &str) -> Vec<&'static str> {
    parse_sse_stream(text)
        .iter()
        .map(|frame| apply_frame(state, frame))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> RuneTranscriptState {
        RuneTranscriptState::screenshot()
    }

    #[test]
    fn request_body_matches_the_run_command() {
        let req = RunRequest {
            prompt: "hi".to_string(),
            model: "Automatic Fallback".to_string(),
            temperature: 0.7,
            workspace_path: "D:/x".to_string(),
            workspace_id: "ws-harness".to_string(),
            attachments: Vec::new(),
            command_id: next_command_id(),
            id: next_message_id(),
            delivery: "steer".to_string(),
        };
        let body = req.to_json();
        for key in [
            "prompt",
            "model",
            "temperature",
            "workspace_path",
            "workspace_id",
            "attachments",
            "command_id",
            "id",
            "delivery",
        ] {
            assert!(body.get(key).is_some(), "missing {key}");
        }
        assert!(
            body.get("chat_id").is_none(),
            "chat id belongs in the path, not the body"
        );
        assert_eq!(body["temperature"], serde_json::json!(0.7));
        let command_id = body["command_id"].as_str().expect("command id");
        assert!(!command_id.is_empty());
        assert_eq!(
            req.to_json()["command_id"].as_str(),
            Some(command_id),
            "a retry must send the same idempotency key"
        );
    }

    #[test]
    fn sse_framing_handles_events_and_trailing_buffer() {
        let stream = "event: delta\ndata: {\"kind\":\"text\",\"text\":\"hel\"}\n\nevent: delta\ndata: {\"kind\":\"text\",\"text\":\"lo\"}\n\nevent: done\ndata: {\"status\":\"ok\"}";
        let frames = parse_sse_stream(stream);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].event, "delta");
        assert_eq!(frames[2].event, "done");
    }

    #[test]
    fn replay_streams_tokens_then_lands() {
        let mut s = state();
        let n = s.rows.len();
        let statuses = replay(
            &mut s,
            "event: chat\ndata: {\"id\":\"real-chat\"}\n\nevent: delta\ndata: {\"kind\":\"text\",\"text\":\"42\"}\n\nevent: done\ndata: {\"status\":\"ok\"}\n\n",
        );
        assert_eq!(statuses, vec!["chat", "streaming", "done"]);
        assert_eq!(s.rows.len(), n + 1);
        assert_eq!(s.rows.last().unwrap().body, "42");
        assert!(!s.live);
        assert!(s.rows.last().unwrap().final_text == "42");
    }

    #[test]
    fn replay_error_marks_live_row_failed() {
        let mut s = state();
        s.live = true;
        let statuses = replay(&mut s, "event: error\ndata: {\"message\":\"boom\"}\n\n");
        assert_eq!(statuses, vec!["failed"]);
        assert!(!s.live);
        assert_eq!(s.rows.last().unwrap().role, "error");
    }

    #[test]
    fn replay_done_error_fails_like_stream_pipeline() {
        let mut s = state();
        s.live = true;
        let statuses = replay(
            &mut s,
            "event: delta\ndata: {\"kind\":\"text\",\"text\":\"partial\"}\n\nevent: done\ndata: {\"status\":\"error\",\"error\":\"pipeline blew up\"}\n\n",
        );
        assert_eq!(statuses, vec!["streaming", "failed"]);
        assert!(!s.live);
        let last = s.rows.last().unwrap();
        assert_eq!(last.role, "error");
        assert_eq!(last.body, "pipeline blew up");
    }

    #[test]
    fn completion_freezes_timeline_without_client_writes() {
        let mut s = state();
        s.run_started_ms = Some(crate::clock::monotonic_millis() - 1250.0);
        s.live = true;
        let statuses = replay(
            &mut s,
            "event: delta\ndata: {\"kind\":\"reasoning\",\"text\":\"think\"}\n\nevent: delta\ndata: {\"kind\":\"tool_started\",\"tool\":\"grep\",\"args\":\"{\\\"pattern\\\":\\\"x\\\"}\"}\n\nevent: delta\ndata: {\"kind\":\"tool_finished\",\"tool\":\"grep\",\"ok\":true,\"ms\":4,\"text\":\"found\"}\n\nevent: delta\ndata: {\"kind\":\"text\",\"text\":\"answer\"}\n\nevent: delta\ndata: {\"kind\":\"usage\",\"input\":10,\"output\":2}\n\nevent: done\ndata: {\"status\":\"complete\"}\n\n",
        );
        assert_eq!(statuses.last(), Some(&"done"));
        let row = s.rows.last().unwrap();
        assert_eq!(row.body, "answer");
        assert_eq!(row.activity.len(), 2);
        assert_eq!(row.duration, "1s");
        assert!(row.show_trace);
        assert!(row.has_usage);
        assert_eq!(row.tokens_in, 10);
        assert_eq!(row.tokens_out, 2);
    }

    #[test]
    fn persisted_round_trip_matches_the_live_presentation() {
        let mut s = state();
        s.run_started_ms = Some(crate::clock::monotonic_millis() - 1250.0);
        s.live = true;
        replay(
            &mut s,
            "event: delta\ndata: {\"kind\":\"reasoning\",\"text\":\"plan\"}\n\nevent: delta\ndata: {\"kind\":\"tool_started\",\"tool\":\"read\",\"args\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}\n\nevent: delta\ndata: {\"kind\":\"tool_finished\",\"tool\":\"read\",\"ok\":true,\"ms\":3,\"text\":\"ok\"}\n\nevent: delta\ndata: {\"kind\":\"text\",\"text\":\"done\"}\n\nevent: done\ndata: {\"status\":\"complete\"}\n\n",
        );
        let live = s.rows.last().unwrap().clone();
        let metadata = serde_json::json!({
            "liveTimeline": live.timeline.iter().map(crate::stream_accum::segment_to_json).collect::<Vec<_>>(),
            "duration": live.duration,
            "usage": live.run_usage.as_ref().map(|u| u.to_json()).unwrap_or(serde_json::json!({})),
        });
        let payload = serde_json::json!({"messages": [{
            "id": "persisted",
            "role": "assistant",
            "content": live.raw_body,
            "timestamp": "2026-11-12T12:00:00Z",
            "metadata": metadata
        }]});
        let parsed = crate::chats::parse_messages(&payload);
        assert_eq!(parsed[0].body, live.body);
        assert_eq!(parsed[0].final_text, live.final_text);
        assert_eq!(parsed[0].activity, live.activity);
        assert_eq!(parsed[0].duration, live.duration);
        assert_eq!(parsed[0].tokens_in, live.tokens_in);
        assert_eq!(parsed[0].tokens_out, live.tokens_out);
    }

    #[test]
    fn error_after_partial_keeps_partial_then_error_without_client_writes() {
        let mut s = state();
        s.live = true;
        let statuses = replay(
            &mut s,
            "event: delta\ndata: {\"kind\":\"text\",\"text\":\"partial\"}\n\nevent: error\ndata: {\"message\":\"boom\"}\n\n",
        );
        assert_eq!(statuses.last(), Some(&"failed"));
        assert_eq!(s.rows.last().unwrap().role, "error");
        assert_eq!(s.rows.last().unwrap().body, "boom");
        let partial = &s.rows[s.rows.len() - 2];
        assert_eq!(partial.role, "agent");
        assert_eq!(partial.body, "partial");
        assert!(partial.stopped);
    }

    #[test]
    fn usage_frames_meter_the_orb() {
        let mut s = state();
        let statuses = replay(
            &mut s,
            "event: delta\ndata: {\"kind\":\"usage\",\"input\":200000,\"output\":50,\"cached_tokens\":1000,\"cost\":0.002}\n\n",
        );
        assert_eq!(statuses, vec!["metered"]);
        assert_eq!(s.usage.input, 200000);
        assert_eq!(s.usage.output, 50);
        assert_eq!(s.usage.cache_hit, 1000);
        assert!((s.usage.cost - 0.002).abs() < 1e-9);
        assert_eq!(s.usage.active, 200000);
        // 200k/1M = 20%.
        assert!((s.usage.context_percent() - 20.0).abs() < 1e-6);
    }

    #[test]
    fn locked_server_reports_pairing_not_transport_noise() {
        let mut s = state();
        s.live = true;
        let statuses = replay(
            &mut s,
            "event: error\ndata: {\"message\":\"HTTP HTTP/1.1 401 Unauthorized\"}\n\n",
        );
        assert_eq!(statuses, vec!["failed"]);
        assert!(!s.live);
        let body = &s.rows.last().unwrap().body;
        assert!(
            body.contains("locked") && body.contains("401"),
            "unexpected body: {body}"
        );
    }

    #[test]
    fn durable_rebuild_resets_then_appends_snapshots() {
        let mut s = state();
        s.live = true;
        let statuses = replay(
            &mut s,
            "event: delta\ndata: {\"kind\":\"text\",\"text\":\"stale\"}\n\n\
             event: delta\ndata: {\"kind\":\"reset\"}\n\n\
             event: delta\ndata: {\"kind\":\"text_snapshot\",\"text\":\"first\"}\n\n\
             event: delta\ndata: {\"kind\":\"reasoning_snapshot\",\"text\":\"think\"}\n\n\
             event: delta\ndata: {\"kind\":\"text_snapshot\",\"text\":\" second\"}\n\n",
        );
        assert_eq!(
            statuses,
            vec!["streaming", "reset", "snapshot", "snapshot", "snapshot"]
        );
        let acc = s.rows.last().unwrap().accum.as_ref().unwrap();
        assert_eq!(acc.text, "first second");
        assert_eq!(acc.reasoning, "think");
        // text, reasoning, then text again: order is preserved.
        assert_eq!(acc.segments.len(), 3);
    }

    #[test]
    fn canonical_step_and_tool_events_fold_like_upstream() {
        let mut s = state();
        s.live = true;
        let full = "a".repeat(400);
        let sse = format!(
            "event: session.step.started\ndata: {{\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"agent\":\"dev\",\"model\":{{\"providerID\":\"anthropic\",\"id\":\"claude-sonnet-4-5\"}},\"started\":1700000000000}}\n\n\
             event: session.step.first-token\ndata: {{\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\"}}\n\n\
             event: session.tool.input.started\ndata: {{\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"id\":\"call-42\",\"name\":\"read\"}}\n\n\
             event: session.tool.input.delta\ndata: {{\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"id\":\"call-42\",\"delta\":\"{{\\\"path\\\":\\\"x\\\"}}\"}}\n\n\
             event: session.tool.input.ended\ndata: {{\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"id\":\"call-42\",\"text\":\"{{\\\"path\\\":\\\"x\\\"}}\"}}\n\n\
             event: session.step.streamed\ndata: {{\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\"}}\n\n\
             event: session.tool.called\ndata: {{\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"id\":\"call-42\",\"input\":{{\"path\":\"x\"}},\"executed\":false}}\n\n\
             event: session.tool.success\ndata: {{\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"id\":\"call-42\",\"content\":[{{\"type\":\"text\",\"text\":\"{full}\"}}],\"metadata\":{{\"extra\":1,\"sessionID\":\"child-7\"}},\"executed\":false}}\n\n\
             event: session.tool.success\ndata: {{\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"id\":\"call-42\",\"content\":[{{\"type\":\"text\",\"text\":\"{full}\"}}],\"metadata\":{{\"extra\":1,\"sessionID\":\"child-7\"}},\"executed\":false}}\n\n"
        );
        let statuses = replay(&mut s, &sse);
        assert_eq!(
            statuses,
            vec!["step", "noted", "tool", "tool", "tool", "noted", "tool", "tool", "tool"]
        );
        let row = s.rows.last().unwrap();
        assert_eq!(row.metadata["model"]["id"], "claude-sonnet-4-5");
        assert_eq!(row.agent_name, "dev");
        let acc = row.accum.as_ref().unwrap();
        assert_eq!(
            acc.tool_events.len(),
            1,
            "duplicate replay must not add a second tool"
        );
        let ev = &acc.tool_events[0];
        assert_eq!(ev.id, "call-42");
        assert_eq!(ev.status, crate::stream_accum::ToolStatus::Completed);
        assert_eq!(ev.args.as_deref(), Some(r#"{"path":"x"}"#));
        assert_eq!(ev.preview.as_deref(), Some(full.as_str()));
        assert_eq!(ev.metadata.as_ref().unwrap()["extra"], 1);
        assert_eq!(ev.child_session.as_deref(), Some("child-7"));
        let segment_full = acc.segments.iter().any(|seg| match seg {
            crate::stream_accum::StreamSegment::Tool { ev } => {
                ev.id == "call-42" && ev.preview.as_deref() == Some(full.as_str())
            }
            _ => false,
        });
        assert!(segment_full, "segment carries the enriched tool event");
    }

    #[test]
    fn canonical_text_parts_are_idempotent_and_usage_is_cumulative() {
        let mut s = state();
        s.live = true;
        let deltas = "event: session.step.started\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"agent\":\"dev\",\"model\":{\"providerID\":\"p\",\"id\":\"m\"},\"started\":1700000000000}\n\n\
             event: session.reasoning.started\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"ordinal\":0}\n\n\
             event: session.reasoning.delta\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"ordinal\":0,\"delta\":\"think\"}\n\n\
             event: session.reasoning.ended\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"ordinal\":0,\"text\":\"think\"}\n\n\
             event: session.text.started\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"ordinal\":0}\n\n\
             event: session.text.delta\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"ordinal\":0,\"delta\":\"Hel\"}\n\n\
             event: session.text.delta\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"ordinal\":0,\"delta\":\"lo\"}\n\n\
             event: session.text.ended\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"ordinal\":0,\"text\":\"Hello\"}\n\n\
             event: session.step.ended\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"finish\":\"stop\",\"cost\":0.25,\"tokens\":{\"input\":7,\"output\":2,\"reasoning\":1,\"cache\":{\"read\":3,\"write\":0}}}\n\n\
             event: session.usage.updated\ndata: {\"sessionID\":\"c1\",\"cost\":0.25,\"tokens\":{\"input\":7,\"output\":2,\"reasoning\":1,\"cache\":{\"read\":3,\"write\":0}}}\n\n";
        replay(&mut s, deltas);
        replay(&mut s, deltas);
        let row = s.rows.last().unwrap();
        let acc = row.accum.as_ref().unwrap();
        assert_eq!(acc.text, "Hello");
        assert_eq!(acc.reasoning, "think");
        assert_eq!(
            acc.segments.len(),
            2,
            "replay replaces parts, never duplicates"
        );
        assert_eq!(acc.usage.input, 10);
        assert_eq!(acc.usage.output, 3);
        assert_eq!(acc.usage.cache_hit, 3);
        assert!((acc.usage.cost - 0.25).abs() < 1e-9);
        assert_eq!(s.usage.input, 10);
        assert_eq!(s.usage.output, 3);
        assert_eq!(s.usage.cache_hit, 3);
        assert_eq!(s.usage.active, 10);
        assert_eq!(
            s.usage.calls.len(),
            1,
            "absolute totals update without double counting"
        );
    }

    #[test]
    fn canonical_stream_finalizes_final_text_and_activity() {
        let mut s = state();
        s.run_started_ms = Some(crate::clock::monotonic_millis() - 1250.0);
        s.live = true;
        let statuses = replay(
            &mut s,
            "event: session.step.started\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"agent\":\"dev\",\"model\":{\"providerID\":\"p\",\"id\":\"m\"},\"started\":1700000000000}\n\n\
             event: session.reasoning.started\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"ordinal\":0}\n\n\
             event: session.reasoning.delta\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"ordinal\":0,\"delta\":\"think\"}\n\n\
             event: session.reasoning.ended\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"ordinal\":0,\"text\":\"think\"}\n\n\
             event: session.text.started\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"ordinal\":0}\n\n\
             event: session.text.delta\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"ordinal\":0,\"delta\":\"Working\"}\n\n\
             event: session.text.ended\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"ordinal\":0,\"text\":\"Working\"}\n\n\
             event: session.tool.input.started\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"id\":\"call-1\",\"name\":\"read\"}\n\n\
             event: session.tool.called\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"id\":\"call-1\",\"input\":{\"path\":\"a.txt\"},\"executed\":false}\n\n\
             event: session.tool.success\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"id\":\"call-1\",\"content\":[{\"type\":\"text\",\"text\":\"hello\"}],\"executed\":false}\n\n\
             event: session.text.started\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"ordinal\":1}\n\n\
             event: session.text.delta\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"ordinal\":1,\"delta\":\"Done\"}\n\n\
             event: session.text.ended\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"ordinal\":1,\"text\":\"Done\"}\n\n\
             event: session.usage.updated\ndata: {\"sessionID\":\"c1\",\"cost\":0.01,\"tokens\":{\"input\":7,\"output\":2,\"reasoning\":1,\"cache\":{\"read\":3,\"write\":0}}}\n\n\
             event: done\ndata: {\"status\":\"complete\"}\n\n",
        );
        assert_eq!(statuses.last(), Some(&"done"));
        let row = s.rows.last().unwrap();
        assert_eq!(row.body, "Done");
        assert_eq!(row.final_text, "Done");
        assert!(row.show_trace);
        assert!(row.has_usage);
        assert_eq!(row.tokens_in, 10);
        assert_eq!(row.tokens_out, 3);
        assert_eq!(row.duration, "1s");
        assert_eq!(row.timeline.len(), 4, "{:?}", row.timeline);
        assert_eq!(row.activity.len(), 3, "{:?}", row.activity);
    }

    #[test]
    fn canonical_retry_and_compaction_status_fold() {
        let mut s = state();
        s.live = true;
        replay(
            &mut s,
            "event: session.retry.scheduled\ndata: {\"sessionID\":\"c1\",\"assistantMessageID\":\"step-1\",\"attempt\":2,\"at\":1700000000123,\"error\":{\"type\":\"provider.transport\",\"message\":\"lost\"}}\n\n\
             event: session.compaction.started\ndata: {\"sessionID\":\"c1\",\"reason\":\"auto\"}\n\n\
             event: session.compaction.ended\ndata: {\"sessionID\":\"c1\",\"reason\":\"auto\",\"text\":\"summary\",\"tokens\":{\"input\":4,\"output\":2,\"reasoning\":0,\"cache\":{\"read\":1,\"write\":0}}}\n\n",
        );
        let row = s.rows.last().unwrap();
        assert_eq!(row.retry.as_ref().unwrap().attempt, 2);
        let status = row.live_status.as_ref().unwrap();
        assert_eq!(status.kind, "compaction_completed");
        assert_eq!(status.reason.as_deref(), Some("auto"));
        assert_eq!(status.input_tokens, Some(4));
        assert_eq!(status.output_tokens, Some(2));
    }

    #[test]
    fn durable_rebuild_skips_user_rows_and_usage() {
        let user = SseFrame::new(
            "delta",
            serde_json::json!({"kind":"text","role":"user","text":"hello"}),
        );
        assert!(durable_ui_frame(user).is_none());

        let usage = SseFrame::new(
            "delta",
            serde_json::json!({"kind":"usage","role":"assistant","input":10}),
        );
        assert!(durable_ui_frame(usage).is_none());

        let text = SseFrame::new(
            "delta",
            serde_json::json!({"kind":"text","role":"assistant","text":"answer"}),
        )
        .with_seq(Some(7));
        let mapped = durable_ui_frame(text).unwrap();
        assert_eq!(mapped.data["kind"], serde_json::json!("text_snapshot"));
        assert_eq!(mapped.data["text"], serde_json::json!("answer"));
        assert_eq!(mapped.seq, Some(7));

        let canonical = SseFrame::new(
            "session.text.ended",
            serde_json::json!({"sessionID":"c1","assistantMessageID":"m1","ordinal":0,"text":"hi"}),
        )
        .with_seq(Some(8));
        let mapped = durable_ui_frame(canonical).unwrap();
        assert_eq!(mapped.event, "session.text.ended");
        assert_eq!(mapped.seq, Some(8));

        let tool = SseFrame::new(
            "delta",
            serde_json::json!({"kind":"tool_finished","tool":"grep","preview":"found"}),
        );
        let mapped = durable_ui_frame(tool).unwrap();
        assert_eq!(mapped.data["text"], serde_json::json!("found"));
    }

    #[test]
    fn control_frames_do_not_touch_the_transcript() {
        let mut s = state();
        let before = s.rows.len();
        assert_eq!(
            apply_frame(
                &mut s,
                &SseFrame::new("server.connected", serde_json::json!({"running":true}))
            ),
            "connected"
        );
        assert_eq!(
            apply_frame(&mut s, &SseFrame::new("log.synced", serde_json::json!({}))),
            "synced"
        );
        assert_eq!(s.rows.len(), before);
    }

    #[test]
    fn stage_abort_drops_live_but_keeps_inbox() {
        use crate::rune_transcript::stage_abort;
        let mut s = state();
        s.rows.push(RowData {
            key: LIVE_ROW_KEY.to_string(),
            role: "agent",
            is_streaming: true,
            accum: Some(StreamAccum::default()),
            ..RowData::default()
        });
        s.live = true;
        stage_abort(&mut s);
        assert!(!s.live);
        assert!(s.aborting);
        // Idempotent: a dead run stays dead.
        stage_abort(&mut s);
        assert!(!s.live);
    }
}
