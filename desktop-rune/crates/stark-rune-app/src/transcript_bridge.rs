//! Stark rows → canonical OpenCode transcript model (the bridge).
//!
//! Stark's chat data (persisted rows + the live stream accumulator) is
//! converted to OpenCode wire JSON and fed through the canonical
//! `opencode_kit::model::parse_messages`, producing the exact
//! `Transcript`/`Message`/`Assistant`/`Part`/`ToolPayload` model the
//! canonical `session-view` timeline renders. This file is the *only*
//! Stark-written code in the chat data path besides the timeline host
//! (`canonical_host.rs`); everything downstream is upstream code, in place
//! from the pinned submodule (`docs/ui-parity-ledger.md`).
//!
//! Naming/metadata normalization Stark→canonical happens here and only
//! here: tool aliases (`bash`→`shell`, `call_subagent`→`subagent`, …),
//! argument aliases (`file_path`→`filePath`, `old_string`→`oldString`, …),
//! and the canonical tool metadata keys the payload scanner reads
//! (`output`, `sessionID`, `shellID`, `files`, …).

use std::rc::Rc;

use serde_json::{json, Value};

use crate::rune_transcript::{RowData, RuneTranscriptState};
use crate::stream_accum::{LiveToolEvent, StreamSegment, ToolStatus, TraceStep};

/// Cached canonical transcript for one thread.
#[derive(Clone)]
pub struct CanonicalCache {
    pub fingerprint: u64,
    pub transcript: Rc<opencode_kit::model::Transcript>,
}

/// The thread's canonical transcript, rebuilt only when its rows changed.
/// Cheap length-based fingerprint (see `fingerprint`): the bridge rebuild is
/// O(rows) and happens at most once per fingerprint per frame, because the
/// host's `with_transcript` serves every later lookup from this cache.
pub fn canonical_transcript(state: &RuneTranscriptState) -> Rc<opencode_kit::model::Transcript> {
    let fp = fingerprint(state);
    {
        let cache = state.canonical_cache.borrow();
        if let Some(cached) = cache.as_ref() {
            if cached.fingerprint == fp {
                return Rc::clone(&cached.transcript);
            }
        }
    }
    let transcript = Rc::new(build_transcript(state));
    *state.canonical_cache.borrow_mut() = Some(CanonicalCache {
        fingerprint: fp,
        transcript: Rc::clone(&transcript),
    });
    transcript
}

/// Cheap change fingerprint over everything the bridge reads. Lengths and
/// statuses (not body bytes) keep this O(rows + segments) per lookup;
/// streaming appends change a length, tool settles change status/ms/ok.
pub fn fingerprint(state: &RuneTranscriptState) -> u64 {
    fn mix(h: &mut u64, v: u64) {
        *h ^= v.wrapping_add(0x9e37_79b9_7f4a_7c15);
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    fn mix_str(h: &mut u64, s: &str) {
        // Length + edge bytes: catches same-length head/tail edits without
        // hashing whole bodies on every host lookup.
        mix(h, s.len() as u64);
        let b = s.as_bytes();
        let take = b.len().min(8);
        for i in 0..take {
            mix(h, u64::from(b[i]) << (i * 8));
            mix(h, u64::from(b[b.len() - 1 - i]) << (i * 8));
        }
    }
    fn mix_segment(h: &mut u64, seg: &StreamSegment) {
        match seg {
            StreamSegment::Reasoning { text, ms, agent } => {
                mix(h, 1);
                mix_str(h, text);
                mix(h, ms.unwrap_or(u64::MAX));
                if let Some(agent) = agent {
                    mix_str(h, agent);
                }
            }
            StreamSegment::Text { text, agent } => {
                mix(h, 2);
                mix_str(h, text);
                if let Some(agent) = agent {
                    mix_str(h, agent);
                }
            }
            StreamSegment::Tool { ev } => {
                mix(h, 3);
                mix_str(h, &ev.id);
                mix_str(h, &ev.name);
                mix(
                    h,
                    ev.status.wire().len() as u64 + ev.status.wire().as_bytes()[0] as u64,
                );
                mix(h, ev.ok.map_or(9, |ok| ok as u64));
                mix(h, ev.ms.unwrap_or(u64::MAX));
                if let Some(args) = &ev.args {
                    mix_str(h, args);
                }
                if let Some(preview) = &ev.preview {
                    mix_str(h, preview);
                }
                if let Some(metadata) = &ev.metadata {
                    mix(h, metadata.to_string().len() as u64);
                }
                mix(h, ev.children.len() as u64);
                for child in &ev.children {
                    mix_str(h, &child.chat_id);
                }
                if let Some(child_session) = &ev.child_session {
                    mix_str(h, child_session);
                }
                if let Some(background) = &ev.background_status {
                    mix_str(h, background);
                }
            }
        }
    }

    let mut h = 0xcbf2_9ce4_8422_2325u64;
    mix_str(&mut h, &state.chat_id);
    mix_str(&mut h, &state.model);
    mix(&mut h, state.live as u64);
    mix(&mut h, state.voice.live as u64);
    mix_str(&mut h, &state.voice.live_text);
    mix(&mut h, state.rows.len() as u64);
    for row in &state.rows {
        mix_str(&mut h, &row.key);
        mix_str(&mut h, row.role);
        mix_str(&mut h, &row.at);
        mix_str(&mut h, &row.body);
        mix_str(&mut h, &row.raw_body);
        mix_str(&mut h, &row.final_text);
        mix_str(&mut h, &row.thinking);
        mix_str(&mut h, &row.duration);
        mix_str(&mut h, &row.agent_name);
        mix(&mut h, row.is_streaming as u64);
        mix(&mut h, row.stopped as u64);
        mix_str(&mut h, &row.event);
        mix_str(&mut h, &row.event_status);
        mix_str(&mut h, &row.event_summary);
        mix(&mut h, row.tokens_in);
        mix(&mut h, row.tokens_out);
        mix(&mut h, row.timeline.len() as u64);
        for seg in &row.timeline {
            mix_segment(&mut h, seg);
        }
        mix(&mut h, row.activity.len() as u64);
        for seg in &row.activity {
            mix_segment(&mut h, seg);
        }
        mix(&mut h, row.steps.len() as u64);
        for step in &row.steps {
            mix_str(&mut h, &step.id);
            mix_str(&mut h, &step.kind);
            mix_str(&mut h, &step.tool_name);
            mix_str(&mut h, &step.content);
            mix(&mut h, step.is_error as u64);
        }
        mix(&mut h, row.turn_runs.len() as u64);
        for run in &row.turn_runs {
            mix_str(&mut h, &run.final_text);
            mix_str(&mut h, &run.duration);
            mix(&mut h, run.activity.len() as u64);
            for seg in &run.activity {
                mix_segment(&mut h, seg);
            }
        }
        if let Some(accum) = &row.accum {
            mix_str(&mut h, &accum.text);
            mix_str(&mut h, &accum.reasoning);
            mix(&mut h, accum.segments.len() as u64);
            for seg in &accum.segments {
                mix_segment(&mut h, seg);
            }
            mix(&mut h, accum.tool_events.len() as u64);
            if let Some(status) = &accum.status {
                mix_str(&mut h, &status.kind);
                mix(&mut h, status.input_tokens.unwrap_or(0));
                mix(&mut h, status.output_tokens.unwrap_or(0));
            }
            if let Some(retry) = &accum.retry {
                mix(&mut h, retry.attempt);
                mix(&mut h, retry.at);
            }
        }
        mix(&mut h, row.attachments.len() as u64);
        if row.metadata.is_object() {
            mix(&mut h, 77);
            for key in ["agents", "skills", "files", "attachments"] {
                mix(
                    &mut h,
                    row.metadata[key]
                        .as_array()
                        .map(|a| a.len() as u64)
                        .unwrap_or(0),
                );
            }
        }
        for att in &row.attachments {
            mix_str(&mut h, &att.id);
            mix_str(&mut h, &att.path);
            mix_str(&mut h, att.url.as_deref().unwrap_or(""));
            mix(&mut h, att.size);
        }
    }
    // The staged revert boundary changes the visible transcript without
    // changing any row.
    mix_str(&mut h, state.rewind_staged.as_deref().unwrap_or(""));
    h
}

/// Build the canonical transcript for a thread from its Stark rows.
pub fn build_transcript(state: &RuneTranscriptState) -> opencode_kit::model::Transcript {
    let mut wire: Vec<Value> = Vec::with_capacity(state.rows.len());
    // `parse_messages` sorts by (created, id): keep created strictly
    // increasing in row order so the canonical order is Stark's order.
    let mut cursor: i64 = SYNTHETIC_BASE;
    // A locally staged revert hides the tail at the boundary (upstream
    // `visible_len(revert)` semantics) until commit truncates for real.
    let staged_cut = state
        .rewind_staged
        .as_ref()
        .and_then(|mid| state.rows.iter().position(|r| &r.key == mid));
    let visible_rows = match staged_cut {
        Some(idx) => &state.rows[..idx],
        None => &state.rows[..],
    };
    for row in visible_rows {
        let next = |at: &str, cursor: &mut i64| -> i64 {
            let parsed = iso_ms(at).unwrap_or(0);
            let created = parsed.max(*cursor);
            *cursor = created + 1;
            created
        };
        match row.event.as_str() {
            "compaction" => {
                let created = next(&row.at, &mut cursor);
                wire.push(compaction_message(row, created));
            }
            "aborted" => {
                let created = next(&row.at, &mut cursor);
                wire.push(aborted_message(row, created));
            }
            _ if is_background_result(row) => {
                let created = next(&row.at, &mut cursor);
                wire.push(synthetic_message(row, created));
            }
            _ if row.role == "user" => {
                let created = next(&row.at, &mut cursor);
                wire.push(user_message(row, created));
            }
            _ if row.role == "error" => {
                let created = next(&row.at, &mut cursor);
                wire.push(error_message(row, created));
            }
            _ if row.role == "agent" || row.role == "assistant" => {
                for message in agent_messages(state, row, &mut cursor) {
                    wire.push(message);
                }
            }
            _ => {
                // System/other rows: canonical text notices.
                if row.body.trim().is_empty() && row.raw_body.trim().is_empty() {
                    continue;
                }
                let created = next(&row.at, &mut cursor);
                let text = first_nonempty(&[&row.body, &row.raw_body]);
                wire.push(json!({
                    "id": row.key,
                    "type": "system",
                    "text": text,
                    "description": text,
                    "time": { "created": created },
                }));
            }
        }
    }
    // The live dictation interim bubble (`voice-live-input`) is a real
    // message in the old renderer; keep it as a trailing user message so
    // speaking into an empty/live chat shows the same interim text.
    if state.voice.live && !state.voice.live_text.trim().is_empty() {
        wire.push(json!({
            "id": "voice-live-input",
            "type": "user",
            "text": state.voice.live_text,
            "time": { "created": cursor },
        }));
    }
    let session = if state.chat_id.trim().is_empty() {
        "stark-thread".to_string()
    } else {
        state.chat_id.clone()
    };
    opencode_kit::model::Transcript::new(
        session,
        opencode_kit::model::parse_messages(&json!({ "data": wire })),
    )
}

const SYNTHETIC_BASE: i64 = 1_700_000_000_000;

fn first_nonempty<'a>(values: &[&'a str]) -> &'a str {
    values
        .iter()
        .find(|v| !v.trim().is_empty())
        .copied()
        .unwrap_or("")
}

fn iso_ms(at: &str) -> Option<i64> {
    let at = at.trim();
    if at.is_empty() {
        return None;
    }
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(at) {
        return Some(parsed.timestamp_millis());
    }
    // Naive `YYYY-MM-DDTHH:MM:SS[.f]` stamps are read as UTC (the honest
    // minimum; display clocks degrade, ordering does not).
    chrono::NaiveDateTime::parse_from_str(at, "%Y-%m-%dT%H:%M:%S%.f")
        .ok()
        .map(|naive| naive.and_utc().timestamp_millis())
}

fn duration_ms(duration: &str) -> Option<i64> {
    let duration = duration.trim();
    if duration.is_empty() {
        return None;
    }
    // Backend durations read `8s`, `1m 05s`, `1h 02m` (canonical elapsed).
    let mut total: i64 = 0;
    let mut seen = false;
    for token in duration.split_whitespace() {
        let (num, mult) = if let Some(n) = token.strip_suffix('h') {
            (n, 3_600_000)
        } else if let Some(n) = token.strip_suffix('m') {
            (n, 60_000)
        } else if let Some(n) = token.strip_suffix('s') {
            (n, 1_000)
        } else if let Some(n) = token.strip_suffix("ms") {
            (n, 1)
        } else {
            (token, 1_000)
        };
        if let Ok(value) = num.parse::<i64>() {
            total += value * mult;
            seen = true;
        }
    }
    seen.then_some(total)
}

fn user_message(row: &RowData, created: i64) -> Value {
    let text = first_nonempty(&[&row.body, &row.raw_body]);
    let mut message = json!({
        "id": row.key,
        "type": "user",
        "text": text,
        "time": { "created": created },
    });
    // Canonical user files need inline data (`parse_attachment` reads
    // `data`/`uri`): data-URL attachments pass through; on-disk path
    // attachments (native) are inlined as data URIs so bubbles, thumbnails
    // and media render canonically. Server-URL-only attachments (wasm)
    // stay dropped until the host media-fetch path lands (ledger gap 6).
    let files: Vec<Value> = row
        .attachments
        .iter()
        .filter_map(|att| {
            let uri = attachment_uri(att)?;
            Some(json!({
                "type": "file",
                "mime": att.file_type,
                "name": att.name,
                "uri": uri,
            }))
        })
        .collect();
    if !files.is_empty() {
        message["files"] = json!(files);
    }
    // Canonical user parse reads mentions/secrets/quotes/path-attachments
    // from `metadata` — pass Stark's persisted object through verbatim.
    if row.metadata.is_object() {
        message["metadata"] = row.metadata.clone();
    }
    message
}

/// Background shell/subagent/script completions arrive in Stark histories
/// as `<background-result …>` text rows; canonical parse turns the same
/// text into Finished/Job notices when the message type is `synthetic`.
fn is_background_result(row: &RowData) -> bool {
    first_nonempty(&[&row.body, &row.raw_body])
        .trim_start()
        .starts_with("<background-result")
}

fn synthetic_message(row: &RowData, created: i64) -> Value {
    let text = first_nonempty(&[&row.body, &row.raw_body]);
    let head = text.split('>').next().unwrap_or(text);
    let attr = |name: &str| -> Option<String> {
        let needle = format!("{name}=\"");
        let start = head.find(&needle)? + needle.len();
        let rest = &head[start..];
        let end = rest.find('"')?;
        Some(rest[..end].to_string())
    };
    let mut metadata = json!({});
    if let Some(kind) = attr("kind") {
        metadata["source"] = json!(kind);
    }
    if let Some(state) = attr("state") {
        metadata["state"] = json!(state);
    }
    json!({
        "id": row.key,
        "type": "synthetic",
        "text": text,
        "metadata": metadata,
        "time": { "created": created },
    })
}

/// Inline data URI for one Stark attachment, when one is honestly
/// available: an existing `data:` URL, or (native only) the local upload
/// path / `file:` URL read once per bridge rebuild (the canonical cache
/// rebuilds only on fingerprint change, and attachment identity is part
/// of that fingerprint).
fn attachment_uri(att: &crate::chats::ChatAttachment) -> Option<String> {
    if let Some(url) = att.url.as_deref() {
        if url.starts_with("data:") {
            return Some(url.to_string());
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let path = att.path.trim();
        let path = if !path.is_empty() {
            path
        } else if let Some(url) = att.url.as_deref() {
            url.strip_prefix("file://").unwrap_or("")
        } else {
            ""
        };
        if !path.is_empty() {
            if let Ok(bytes) = std::fs::read(path) {
                const MAX_INLINE_BYTES: usize = 16 * 1024 * 1024;
                if bytes.len() <= MAX_INLINE_BYTES {
                    use base64::Engine as _;
                    let mime = if att.file_type.trim().is_empty() {
                        guess_mime(path)
                    } else {
                        att.file_type.as_str()
                    };
                    return Some(format!(
                        "data:{mime};base64,{}",
                        base64::engine::general_purpose::STANDARD.encode(bytes)
                    ));
                }
            }
        }
    }
    None
}

#[cfg(not(target_arch = "wasm32"))]
fn guess_mime(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".pdf") {
        "application/pdf"
    } else if lower.ends_with(".mp3") {
        "audio/mpeg"
    } else if lower.ends_with(".wav") {
        "audio/wav"
    } else if lower.ends_with(".mp4") {
        "video/mp4"
    } else if lower.ends_with(".md") || lower.ends_with(".markdown") {
        "text/markdown"
    } else if lower.ends_with(".txt") {
        "text/plain"
    } else {
        "application/octet-stream"
    }
}

fn compaction_message(row: &RowData, created: i64) -> Value {
    let status = match row.event_status.as_str() {
        "failed" | "error" => "failed",
        "running" => "running",
        _ => "completed",
    };
    let mut message = json!({
        "id": row.key,
        "type": "compaction",
        "status": status,
        "summary": row.event_summary,
        "time": { "created": created },
    });
    if row.event_input > 0 || row.event_output > 0 || row.event_tokens_before > 0 {
        message["tokens"] = json!({
            "input": row.event_input,
            "output": row.event_output,
            "cache": { "read": 0, "write": 0 },
            "reasoning": 0,
        });
    }
    if !row.event_error_message.is_empty() || row.event_status == "failed" {
        message["error"] = json!({
            "type": row.event_error_type,
            "message": row.event_error_message,
        });
    }
    message
}

fn aborted_message(row: &RowData, created: i64) -> Value {
    let text = first_nonempty(&[&row.body, &row.raw_body]);
    json!({
        "id": row.key,
        "type": "assistant",
        "time": { "created": created, "completed": created },
        "content": if text.is_empty() { json!([]) } else { json!([{ "type": "text", "text": text }]) },
        "error": { "type": "aborted", "message": text },
    })
}

fn error_message(row: &RowData, created: i64) -> Value {
    let text = first_nonempty(&[&row.body, &row.raw_body]);
    json!({
        "id": row.key,
        "type": "assistant",
        "time": { "created": created, "completed": created },
        "content": if text.is_empty() { json!([]) } else { json!([{ "type": "text", "text": text }]) },
        "error": { "type": "error", "message": text },
    })
}

/// One Stark agent row → one canonical assistant message per run (a turn's
/// earlier runs are carried on the owner row by `coalesce_agent_turns`).
fn agent_messages(state: &RuneTranscriptState, row: &RowData, cursor: &mut i64) -> Vec<Value> {
    // Persisted agent timestamps stamp the END of the run (finalize writes
    // `now`): recover the step start by subtracting the recorded duration
    // so canonical elapsed/hover clocks read like the server's.
    let total_duration_ms = duration_ms(&row.duration).unwrap_or(0);
    let end_ms = iso_ms(&row.at).unwrap_or(0);
    let created_row = if row.is_streaming || end_ms == 0 {
        end_ms.max(*cursor)
    } else {
        (end_ms - total_duration_ms).max(*cursor)
    };
    let runs = crate::rune_transcript::turn_runs_of(row);
    // Live rows carry their segments on the accumulator, which
    // `turn_runs_of`'s activity/timeline/steps projections never read —
    // without this fallback every live turn bridges to an empty assistant
    // (canonical shows only the Working tail).
    let runs = if runs.len() == 1 && runs[0].activity.is_empty() {
        match &row.accum {
            Some(accum) if !accum.segments.is_empty() => vec![crate::rune_transcript::TurnRun {
                activity: accum.segments.clone(),
                final_text: String::new(),
                duration: runs[0].duration.clone(),
                agent_name: runs[0].agent_name.clone(),
                stopped: runs[0].stopped,
            }],
            _ => runs,
        }
    } else {
        runs
    };
    let multi = runs.len() > 1 || !row.turn_runs.is_empty();
    let mut messages = Vec::with_capacity(runs.len().max(1));
    for (index, run) in runs.iter().enumerate() {
        let created = created_row.max(*cursor);
        *cursor = created + 1;
        let id = if multi && index + 1 < runs.len() {
            format!("{}-run{index}", row.key)
        } else {
            row.key.clone()
        };
        let last = index + 1 == runs.len();
        let streaming = row.is_streaming && last && row.accum.is_some();
        let parts = run_parts(
            row,
            &run.activity,
            &run.final_text,
            created,
            streaming,
            multi,
        );
        if parts.is_empty() && !streaming {
            // Fully empty settled agent rows carry no canonical turn.
            continue;
        }
        let duration = duration_ms(&run.duration).or_else(|| {
            if last {
                duration_ms(&row.duration)
            } else {
                None
            }
        });
        let mut message = json!({
            "id": id,
            "type": "assistant",
            "content": parts,
            "time": { "created": created },
        });
        if !streaming {
            let completed = match duration {
                Some(ms) => created + ms,
                None => created,
            };
            message["time"]["completed"] = json!(completed);
        }
        let agent = first_nonempty(&[
            &run.agent_name,
            &row.agent_name,
            row.accum.as_ref().map(|a| a.agent.as_str()).unwrap_or(""),
        ]);
        if !agent.is_empty() {
            message["agent"] = json!(agent);
        }
        if last {
            // Settled rows carry their model in persisted metadata when the
            // backend recorded it; live rows fall back to the dock model.
            let meta_model = match row.metadata.get("model") {
                Some(m @ Value::Object(_)) => Some(m.clone()),
                Some(Value::String(s)) if !s.trim().is_empty() => {
                    Some(json!({ "id": s, "providerID": "", "variant": "" }))
                }
                _ => None,
            };
            if let Some(model) = meta_model {
                message["model"] = model;
            } else if row.is_streaming
                && !state.model.trim().is_empty()
                && state.model != "Automatic Fallback"
            {
                message["model"] = json!({ "id": state.model, "providerID": "", "variant": "" });
            }
        }
        if last && (row.has_usage || row.tokens_in > 0 || row.tokens_out > 0) {
            let (input, output, cache_read) = match &row.run_usage {
                Some(usage) => (usage.input, usage.output, usage.cache_hit),
                None => (row.tokens_in, row.tokens_out, 0),
            };
            message["tokens"] = json!({
                "input": input,
                "output": output,
                "cache": { "read": cache_read, "write": 0 },
                "reasoning": 0,
            });
            message["cost"] = json!(row.run_usage.as_ref().map(|u| u.cost).unwrap_or(0.0));
        }
        if last && row.stopped {
            message["error"] = json!({ "type": "aborted", "message": "Interrupted" });
        }
        if last {
            if let Some(retry) = &row.retry {
                message["retry"] = json!({
                    "attempt": retry.attempt,
                    "at": if retry.at > 0 { retry.at as i64 } else { created },
                    "error": { "message": "" },
                });
            }
            if let Some(artifacts) = &row.artifacts {
                if !artifacts.files.is_empty() {
                    message["snapshot"] = json!({
                        "files": artifacts.files.iter().map(|f| f.path.clone()).collect::<Vec<_>>(),
                    });
                }
            }
        }
        messages.push(message);
        // Upstream wires a run's end with an `idle` notice; the canonical
        // TurnDiff row projects at it when the run changed files (and the
        // host enables turn diffs). Emitted only for artifact-carrying
        // settled runs so plain turns project exactly as before.
        if last
            && !streaming
            && row
                .artifacts
                .as_ref()
                .is_some_and(|artifacts| !artifacts.files.is_empty())
        {
            let created = messages
                .last()
                .and_then(|m| m["time"]["completed"].as_i64())
                .unwrap_or(*cursor);
            messages.push(json!({
                "id": format!("{}-idle", row.key),
                "type": "idle",
                "time": { "created": created },
            }));
            *cursor = (*cursor).max(created + 1);
        }
    }
    // Live compaction notices ride the accumulator, not a persisted row:
    // emit the canonical compaction message the run currently reports so
    // the quiet "Compacting" divider shows mid-run like upstream.
    if let Some(status) = row
        .accum
        .as_ref()
        .and_then(|accum| accum.status.as_ref())
        .filter(|status| status.kind.starts_with("compaction"))
    {
        let mut compaction = json!({
            "id": format!("{}-compaction", row.key),
            "type": "compaction",
            "status": match status.kind.as_str() {
                "compaction_failed" => "failed",
                "compaction_completed" => "completed",
                _ => "running",
            },
            "summary": "",
            "time": { "created": *cursor },
        });
        *cursor += 1;
        if status.input_tokens.is_some() || status.output_tokens.is_some() {
            compaction["tokens"] = json!({
                "input": status.input_tokens.unwrap_or(0),
                "output": status.output_tokens.unwrap_or(0),
                "cache": { "read": 0, "write": 0 },
                "reasoning": 0,
            });
        }
        if status.kind == "compaction_failed" {
            compaction["error"] = json!({
                "type": status.error_type.clone().unwrap_or_default(),
                "message": status.error_message.clone().unwrap_or_default(),
            });
        }
        messages.push(compaction);
    }
    messages
}

/// Ordered canonical parts for one run: activity segments in timeline
/// order, then the final answer text (settled rows).
///
/// `activity`/`final_text` arrive already presented (`present_stream` ran
/// when the row was built: final answer split out of the trailing text run,
/// handoff narration kept in the activity lane). Re-running it here would
/// drop the final text whenever activity is non-empty, so the bridge only
/// converts — live rows present in strict chronological order instead.
fn run_parts(
    row: &RowData,
    activity: &[StreamSegment],
    final_text: &str,
    created: i64,
    streaming: bool,
    multi_run: bool,
) -> Vec<Value> {
    let mut parts: Vec<Value> = Vec::new();
    let mut at = created;
    let mut saw_reasoning = false;
    for segment in activity {
        match segment {
            StreamSegment::Reasoning { text, ms, .. } => {
                if text.trim().is_empty() {
                    continue;
                }
                saw_reasoning = true;
                let started = at;
                let completed = match (ms, streaming) {
                    (Some(ms), _) => Some(started + *ms as i64),
                    (None, true) => None,
                    (None, false) => Some(started),
                };
                if let Some(done) = completed {
                    at = done.max(at + 1);
                }
                let mut part = json!({
                    "type": "reasoning",
                    "text": text,
                    "time": { "created": started },
                });
                if let Some(done) = completed {
                    part["time"]["completed"] = json!(done);
                }
                parts.push(part);
            }
            StreamSegment::Text { text, .. } => {
                if text.trim().is_empty() {
                    continue;
                }
                parts.push(json!({ "type": "text", "text": text }));
            }
            StreamSegment::Tool { ev } => {
                if canonical_tool_name(&ev.name) == "subagent" {
                    parts.extend(subagent_parts(ev, at));
                } else {
                    parts.push(tool_part(ev, at));
                }
                at += ev.ms.map(|ms| ms as i64).unwrap_or(0).max(1);
            }
        }
    }
    if !saw_reasoning && !row.thinking.trim().is_empty() {
        parts.insert(
            0,
            json!({
                "type": "reasoning",
                "text": row.thinking,
                "time": { "created": created, "completed": created },
            }),
        );
    }
    if parts.is_empty() && !row.steps.is_empty() {
        // Legacy rows: steps are the only record of the run's work.
        for step in &row.steps {
            if let Some(part) = step_part(step, at) {
                parts.push(part);
            }
        }
    }
    let final_text = final_text.trim();
    // Settled rows carry the final answer separately from activity; timeline
    // fallback rows may still end with it as a text segment — never twice.
    let trailing_is_final = parts.last().is_some_and(|part| {
        part.get("type").and_then(Value::as_str) == Some("text")
            && part.get("text").and_then(Value::as_str) == Some(final_text)
    });
    if !final_text.is_empty() && !trailing_is_final {
        // Multi-run turns: each run's answer is final for its run, never
        // commentary for the next (canonical phase precedence).
        let mut part = json!({ "type": "text", "text": final_text });
        if multi_run {
            part["native"] = json!({ "phase": "final_answer" });
        }
        parts.push(part);
    } else if parts.is_empty() {
        let body = first_nonempty(&[final_text, &row.body, &row.raw_body]);
        if !body.trim().is_empty() {
            parts.push(json!({ "type": "text", "text": body }));
        }
    }
    parts
}

fn step_part(step: &TraceStep, at: i64) -> Option<Value> {
    let content = step.content.trim();
    match step.kind.as_str() {
        "thought" => {
            if content.is_empty() {
                None
            } else {
                Some(json!({
                    "type": "reasoning",
                    "text": content,
                    "time": { "created": at, "completed": at },
                }))
            }
        }
        "tool" | "command" => {
            let name = canonical_tool_name(&step.tool_name);
            let name = if name.is_empty() {
                if step.child_id.is_some() {
                    "subagent".to_string()
                } else {
                    "tool".to_string()
                }
            } else {
                name
            };
            let mut metadata = json!({});
            if !content.is_empty() {
                metadata["output"] = json!(content);
            }
            if let Some(child) = &step.child_id {
                metadata["sessionID"] = json!(child);
            }
            if !step.label.as_deref().unwrap_or("").is_empty() {
                metadata["name"] = json!(step.label);
            }
            Some(json!({
                "type": "tool",
                "id": if step.id.is_empty() { format!("step-{}", step.tool_name) } else { step.id.clone() },
                "name": name,
                "state": {
                    "status": if step.is_error { "error" } else { "completed" },
                    "input": {},
                    "metadata": metadata,
                    "content": if content.is_empty() { json!([]) } else { json!([{ "type": "text", "text": content }]) },
                },
                "time": { "created": at, "ran": at },
            }))
        }
        _ => {
            if content.is_empty() {
                None
            } else {
                Some(json!({ "type": "text", "text": content }))
            }
        }
    }
}

/// Canonical tool name for a Stark tool name (aliases the backend/tool
/// layer emits vs. the names canonical cards key on).
pub fn canonical_tool_name(name: &str) -> String {
    match name {
        "bash" | "run_command" | "ds_shell" => "shell".to_string(),
        "call_subagent" | "delegate" | "spawn_agent" | "task" | "agent" | "message_agent"
        | "send_message" | "followup_task" => "subagent".to_string(),
        "read_file" | "read_pdf" | "read_image" => "read".to_string(),
        "edit_file" => "edit".to_string(),
        "search_code" => "grep".to_string(),
        "write_file" => "write".to_string(),
        "web_fetch" => "webfetch".to_string(),
        "web_search" => "websearch".to_string(),
        "ask_user_question" => "question".to_string(),
        "list_files" => "list".to_string(),
        "run_code" => "execute".to_string(),
        "apply_patch" | "multiedit" => "patch".to_string(),
        other => other.to_string(),
    }
}

fn tool_part(ev: &LiveToolEvent, at: i64) -> Value {
    tool_part_with(ev, at, None, true)
}

/// One delegation call is one canonical subagent part per child: Stark's
/// `delegate` fans out via `items[]` + parallel `children` refs, while the
/// canonical timeline models each subagent run as its own event row.
fn subagent_parts(ev: &LiveToolEvent, at: i64) -> Vec<Value> {
    let items = ev
        .args
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|value| match value {
            Value::Object(mut map) => map.remove("items"),
            _ => None,
        })
        .and_then(|value| match value {
            Value::Array(items) => Some(items),
            _ => None,
        });
    let Some(items) = items.filter(|items| !items.is_empty()) else {
        return vec![tool_part(ev, at)];
    };
    let last = items.len() - 1;
    items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let session_id = item
                .get("sessionID")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| ev.children.get(index).map(|c| c.chat_id.clone()))
                .or_else(|| (index == 0).then(|| ev.child_session.clone()).flatten());
            tool_part_with(
                ev,
                at,
                Some((format!("{}-{index}", ev.id), item.clone(), session_id)),
                index == last,
            )
        })
        .collect()
}

fn tool_part_with(
    ev: &LiveToolEvent,
    at: i64,
    part_override: Option<(String, Value, Option<String>)>,
    include_output: bool,
) -> Value {
    let name = canonical_tool_name(&ev.name);
    let (part_id, input) = match &part_override {
        Some((id, item, _)) => {
            let synthetic = LiveToolEvent {
                args: Some(item.to_string()),
                ..ev.clone()
            };
            (id.clone(), normalize_input(&name, &synthetic))
        }
        None => (ev.id.clone(), normalize_input(&name, ev)),
    };
    let output = if include_output {
        let text = first_nonempty(&[
            ev.metadata
                .as_ref()
                .and_then(|m| m.get("output"))
                .and_then(Value::as_str)
                .unwrap_or(""),
            ev.preview.as_deref().unwrap_or(""),
            ev.metadata
                .as_ref()
                .and_then(|m| m.get("opencode-kit.output"))
                .and_then(Value::as_str)
                .unwrap_or(""),
        ])
        .to_string();
        if text.is_empty() {
            // Structured MCP/custom outputs ride metadata as JSON values;
            // serialize them as the card body instead of losing them to
            // the 300-char preview.
            match ev
                .metadata
                .as_ref()
                .and_then(|m| m.get("output"))
                .filter(|value| !value.is_null() && !value.is_string())
            {
                Some(value) => serde_json::to_string(value).unwrap_or_default(),
                None => text,
            }
        } else {
            text
        }
    } else {
        String::new()
    };
    let mut metadata = match &ev.metadata {
        Some(Value::Object(map)) => Value::Object(map.clone()),
        Some(other) => json!({ "output": other }),
        None => json!({}),
    };
    if !include_output {
        if let Some(map) = metadata.as_object_mut() {
            map.remove("output");
            map.remove("opencode-kit.output");
        }
    }
    if !output.is_empty() && metadata.get("output").is_none() {
        metadata["output"] = json!(output);
    }
    // Code Mode inner calls: normalize each flattened call's input keys to
    // the canonical scanner vocabulary (Stark backend arg aliases).
    if name == "execute" {
        if let Some(calls) = metadata
            .as_object_mut()
            .and_then(|map| map.get_mut("toolCalls"))
            .and_then(Value::as_array_mut)
        {
            for call in calls.iter_mut() {
                if let Some(input) = call
                    .as_object_mut()
                    .and_then(|obj| obj.get_mut("input"))
                    .and_then(Value::as_object_mut)
                {
                    for (from, to) in [
                        ("file_path", "filePath"),
                        ("filepath", "filePath"),
                        ("old_string", "oldString"),
                        ("new_string", "newString"),
                        ("cmd", "command"),
                        ("run_in_background", "background"),
                    ] {
                        if !input.contains_key(to) {
                            if let Some(value) = input.remove(from) {
                                input.insert(to.to_string(), value);
                            }
                        }
                    }
                }
            }
        }
    }
    // Question answers: Stark's backend returns answers only as the
    // `[USER ANSWERS]` text block (no structured metadata yet — ledgered
    // backend gap). Synthesize canonical `metadata.answers` (one string
    // list per question, in order) so settled question rows show answers.
    if name == "question" && metadata.get("answers").is_none() {
        if let Some(answers) = parse_question_answers(&output) {
            metadata["answers"] = json!(answers);
        }
    }
    // Canonical shell summaries read `exit`; Stark's shell metadata also
    // carries `exitCode` — mirror it so ended shells show their exit.
    if metadata.get("exit").is_none() {
        if let Some(exit) = metadata.get("exitCode").cloned() {
            metadata["exit"] = exit;
        }
    }
    let session_id = match &part_override {
        Some((_, _, session_id)) => session_id.clone(),
        None => ev
            .child_session
            .clone()
            .or_else(|| ev.children.first().map(|c| c.chat_id.clone())),
    };
    if let Some(session_id) = &session_id {
        if metadata.get("sessionID").is_none() {
            metadata["sessionID"] = json!(session_id);
        }
    }
    if let Some(status) = &ev.background_status {
        if metadata.get("status").is_none() {
            metadata["status"] = json!(status);
        }
    }
    let status = match ev.status {
        ToolStatus::Pending => "pending",
        ToolStatus::Running => "running",
        ToolStatus::Completed => "completed",
        ToolStatus::Error => "error",
    };
    let mut state = json!({
        "status": status,
        "input": input,
        "metadata": metadata,
    });
    if !output.is_empty() {
        state["content"] = json!([{ "type": "text", "text": output }]);
    }
    if ev.status == ToolStatus::Error || ev.ok == Some(false) {
        state["error"] = json!({
            "message": if output.is_empty() { format!("{} failed", ev.name) } else { output.clone() },
        });
    }
    json!({
        "type": "tool",
        "id": part_id,
        "name": name,
        "state": state,
        "time": { "created": at, "ran": at + ev.ms.map(|ms| ms as i64).unwrap_or(0) },
    })
}

/// Parse Stark's `[USER ANSWERS]` block (`- {id}: {selected|custom: x|(no answer)}`
/// lines, backend `ask_user_question`) into canonical per-question answer lists.
fn parse_question_answers(text: &str) -> Option<Vec<Value>> {
    let mut answers: Vec<Value> = Vec::new();
    let mut seen = false;
    for line in text.lines() {
        if line.trim() == "[USER ANSWERS]" {
            seen = true;
            continue;
        }
        if !seen {
            continue;
        }
        let Some(rest) = line.trim().strip_prefix("- ") else {
            continue;
        };
        let answer = rest
            .split_once(": ")
            .map(|(_, value)| value.trim())
            .unwrap_or_else(|| rest.trim());
        answers.push(json!([answer]));
    }
    (!answers.is_empty()).then_some(answers)
}

fn normalize_input(name: &str, ev: &LiveToolEvent) -> Value {
    let mut object = match ev
        .args
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
    {
        Some(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    fn rename(map: &mut serde_json::Map<String, Value>, from: &str, to: &str) {
        if !map.contains_key(to) {
            if let Some(value) = map.remove(from) {
                map.insert(to.to_string(), value);
            }
        }
    }
    rename(&mut object, "file_path", "filePath");
    rename(&mut object, "filepath", "filePath");
    rename(&mut object, "old_string", "oldString");
    rename(&mut object, "new_string", "newString");
    if name == "subagent" {
        // Stark delegation shapes (`tool_labels::delegation_target`):
        // call_subagent {name, task}, spawn_agent {task_name: agent, message},
        // delegate items[] handled per-item in `subagent_parts`.
        if !object.contains_key("agent") {
            let agent = object
                .get("subagent_type")
                .cloned()
                .or_else(|| object.get("name").cloned())
                .or_else(|| object.get("task_name").cloned());
            if let Some(agent) = agent {
                object.insert("agent".to_string(), agent);
            }
        }
        let prompt = object
            .get("prompt")
            .cloned()
            .or_else(|| object.get("task").cloned())
            .or_else(|| object.get("message").cloned());
        if let Some(prompt) = &prompt {
            object
                .entry("prompt".to_string())
                .or_insert_with(|| prompt.clone());
        }
        if !object.contains_key("description") {
            let description = object
                .get("title")
                .cloned()
                .or_else(|| object.get("task").cloned())
                .or_else(|| prompt.clone());
            if let Some(description) = description {
                let first_line = match &description {
                    Value::String(s) => {
                        Value::String(s.lines().next().unwrap_or("").trim().to_string())
                    }
                    other => other.clone(),
                };
                object.insert("description".to_string(), first_line);
            }
        }
    }
    if name == "shell" {
        rename(&mut object, "cmd", "command");
        rename(&mut object, "run_in_background", "background");
    }
    Value::Object(object)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment_tool(ev: LiveToolEvent) -> StreamSegment {
        StreamSegment::Tool { ev: Box::new(ev) }
    }

    fn tool_event(name: &str) -> LiveToolEvent {
        LiveToolEvent {
            id: "call-1".to_string(),
            name: name.to_string(),
            args: Some(r#"{"command":"git status"}"#.to_string()),
            status: ToolStatus::Completed,
            ok: Some(true),
            ms: Some(12),
            preview: Some("clean".to_string()),
            agent: None,
            children: Vec::new(),
            child_session: None,
            background_status: None,
            metadata: Some(json!({
                "shellID": "sh_1",
                "output": "clean",
                "exitCode": 0,
                "status": "completed",
                "background": false,
            })),
        }
    }

    fn agent_row(timeline: Vec<StreamSegment>) -> RowData {
        RowData {
            key: "msg-a".to_string(),
            role: "agent",
            at: "2026-12-15T00:00:00Z".to_string(),
            final_text: "done".to_string(),
            duration: "5s".to_string(),
            timeline: timeline.clone(),
            activity: timeline,
            ..RowData::default()
        }
    }

    #[test]
    fn shell_and_reasoning_become_canonical_parts() {
        let mut state = RuneTranscriptState::new_empty();
        state.rows = vec![
            RowData {
                key: "msg-u".to_string(),
                role: "user",
                body: "run it".to_string(),
                at: "2026-12-15T00:00:00Z".to_string(),
                ..RowData::default()
            },
            agent_row(vec![
                StreamSegment::Reasoning {
                    text: "plan".to_string(),
                    agent: None,
                    ms: Some(4000),
                },
                segment_tool(tool_event("bash")),
            ]),
        ];
        let transcript = build_transcript(&state);
        assert_eq!(transcript.messages.len(), 2);
        let opencode_kit::model::Message::Assistant(assistant) = &transcript.messages[1] else {
            panic!("second message is the assistant step");
        };
        assert!(assistant.completed.is_some(), "settled step is completed");
        let parts: Vec<_> = assistant.parts.iter().collect();
        assert!(matches!(
            parts[0],
            opencode_kit::model::Part::Reasoning { .. }
        ));
        let opencode_kit::model::Part::Reasoning {
            started, completed, ..
        } = parts[0]
        else {
            panic!("reasoning part");
        };
        assert_eq!(completed.get().unwrap_or(0) - *started, 4000, "Thought 4s");
        let opencode_kit::model::Part::Tool(tool) = parts[1] else {
            panic!("tool part");
        };
        assert_eq!(tool.name.as_str(), "shell", "bash normalized to shell");
        assert_eq!(tool.payload.summary().command(), Some("git status"));
        assert_eq!(tool.payload.summary().shell_id(), Some("sh_1"));
        assert_eq!(
            tool.payload.output(&tool.status).as_deref(),
            Some("clean"),
            "shell output rides the canonical payload"
        );
        assert!(matches!(parts[2], opencode_kit::model::Part::Text { .. }));
    }

    #[test]
    fn subagent_call_links_child_session() {
        let mut ev = tool_event("call_subagent");
        ev.args = Some(r#"{"name":"Developer","task":"ship it"}"#.to_string());
        ev.child_session = Some("chat-child".to_string());
        ev.metadata = Some(json!({ "sessionID": "chat-child", "title": "ship it" }));
        let mut state = RuneTranscriptState::new_empty();
        state.rows = vec![agent_row(vec![segment_tool(ev)])];
        let transcript = build_transcript(&state);
        let opencode_kit::model::Message::Assistant(assistant) = &transcript.messages[0] else {
            panic!("assistant step");
        };
        let opencode_kit::model::Part::Tool(tool) = &assistant.parts[0] else {
            panic!("tool part");
        };
        assert_eq!(tool.name.as_str(), "subagent");
        assert_eq!(
            tool.payload.summary().subagent_session(),
            Some("chat-child")
        );
        assert_eq!(tool.payload.summary().agent_non_empty(), Some("Developer"));
    }

    #[test]
    fn edit_file_diff_metadata_survives() {
        let mut ev = tool_event("edit");
        ev.args = Some(r#"{"file_path":"a.rs","old_string":"x","new_string":"y"}"#.to_string());
        ev.metadata = Some(json!({
            "files": [{
                "file": "a.rs",
                "status": "modified",
                "additions": 1,
                "deletions": 1,
                "patch": "--- a/a.rs\n+++ b/a.rs\n@@\n-x\n+y\n",
            }],
            "output": "[OK] Edited a.rs",
        }));
        ev.preview = Some("[OK] Edited a.rs".to_string());
        let mut state = RuneTranscriptState::new_empty();
        state.rows = vec![agent_row(vec![segment_tool(ev)])];
        let transcript = build_transcript(&state);
        let opencode_kit::model::Message::Assistant(assistant) = &transcript.messages[0] else {
            panic!("assistant step");
        };
        let opencode_kit::model::Part::Tool(tool) = &assistant.parts[0] else {
            panic!("tool part");
        };
        let files = tool.payload.summary().files();
        assert_eq!(files.len(), 1);
        assert_eq!(&*files[0].file, "a.rs");
        assert!(
            files[0].is_card(),
            "patch + counts draw the canonical diff card"
        );
    }

    #[test]
    fn compaction_row_becomes_compaction_message() {
        let mut state = RuneTranscriptState::new_empty();
        state.rows = vec![RowData {
            key: "msg-c".to_string(),
            role: "agent",
            event: "compaction".to_string(),
            event_status: "completed".to_string(),
            event_summary: "summary".to_string(),
            event_input: 10,
            event_output: 5,
            at: "2026-12-15T00:00:00Z".to_string(),
            ..RowData::default()
        }];
        let transcript = build_transcript(&state);
        let opencode_kit::model::Message::Compaction(c) = &transcript.messages[0] else {
            panic!("compaction message");
        };
        assert_eq!(c.status, opencode_kit::model::CompactionStatus::Completed);
        assert_eq!(c.summary, "summary");
    }

    #[test]
    fn cache_rebuilds_only_on_change() {
        let mut state = RuneTranscriptState::new_empty();
        state.rows = vec![agent_row(vec![segment_tool(tool_event("grep"))])];
        let first = canonical_transcript(&state);
        let second = canonical_transcript(&state);
        assert!(
            Rc::ptr_eq(&first, &second),
            "unchanged rows reuse the cache"
        );
        state.rows[0].timeline[0] = segment_tool(tool_event("read"));
        let third = canonical_transcript(&state);
        assert!(!Rc::ptr_eq(&first, &third), "changed rows rebuild");
    }

    #[test]
    fn legacy_steps_and_thinking_fallback() {
        let mut state = RuneTranscriptState::new_empty();
        state.rows = vec![RowData {
            key: "msg-legacy".to_string(),
            role: "agent",
            at: "2026-12-15T00:00:00Z".to_string(),
            final_text: "answer".to_string(),
            thinking: "why".to_string(),
            steps: vec![TraceStep {
                id: "s1".to_string(),
                kind: "command".to_string(),
                agent: String::new(),
                title: "ls".to_string(),
                content: "a.txt".to_string(),
                tool_name: "shell".to_string(),
                child_id: None,
                label: None,
                child_name: None,
                child_workspace: None,
                is_error: false,
            }],
            ..RowData::default()
        }];
        let transcript = build_transcript(&state);
        let opencode_kit::model::Message::Assistant(assistant) = &transcript.messages[0] else {
            panic!("assistant step");
        };
        assert!(matches!(
            &assistant.parts[0],
            opencode_kit::model::Part::Reasoning { .. }
        ));
        assert!(assistant
            .parts
            .iter()
            .any(|part| matches!(part, opencode_kit::model::Part::Tool(_))));
    }

    #[test]
    fn delegate_items_expand_to_one_part_per_child() {
        use crate::stream_accum::ChildRef;
        let mut ev = tool_event("delegate");
        ev.args = Some(
            r#"{"items":[{"agent":"Developer","task":"build x"},{"agent":"Reviewer","task":"check y"}]}"#
                .to_string(),
        );
        ev.children = vec![
            ChildRef {
                chat_id: "child-1".to_string(),
                ..ChildRef::default()
            },
            ChildRef {
                chat_id: "child-2".to_string(),
                ..ChildRef::default()
            },
        ];
        ev.child_session = None;
        ev.metadata = None;
        ev.preview = Some("spawned".to_string());
        let mut state = RuneTranscriptState::new_empty();
        state.rows = vec![agent_row(vec![segment_tool(ev)])];
        let transcript = build_transcript(&state);
        let opencode_kit::model::Message::Assistant(assistant) = &transcript.messages[0] else {
            panic!("assistant step");
        };
        let tools: Vec<_> = assistant
            .parts
            .iter()
            .filter_map(|part| match part {
                opencode_kit::model::Part::Tool(tool) => Some(tool),
                _ => None,
            })
            .collect();
        assert_eq!(tools.len(), 2, "one canonical part per delegated child");
        assert_eq!(
            tools[0].payload.summary().subagent_session(),
            Some("child-1")
        );
        assert_eq!(
            tools[1].payload.summary().subagent_session(),
            Some("child-2")
        );
        assert_eq!(
            tools[0].payload.summary().agent_non_empty(),
            Some("Developer")
        );
        assert_eq!(
            tools[1].payload.summary().agent_non_empty(),
            Some("Reviewer")
        );
    }

    #[test]
    fn question_answers_synthesized_from_user_answers_block() {
        let mut ev = tool_event("ask_user_question");
        ev.args = Some(
            r#"{"questions":[{"question":"Pick?","options":[{"label":"A"},{"label":"B"}]}]}"#
                .to_string(),
        );
        ev.preview = Some("[USER ANSWERS]\n- q1: A\n- q2: custom: free text".to_string());
        ev.metadata = None;
        let mut state = RuneTranscriptState::new_empty();
        state.rows = vec![agent_row(vec![segment_tool(ev)])];
        let transcript = build_transcript(&state);
        let opencode_kit::model::Message::Assistant(assistant) = &transcript.messages[0] else {
            panic!("assistant step");
        };
        let opencode_kit::model::Part::Tool(tool) = &assistant.parts[0] else {
            panic!("tool part");
        };
        assert_eq!(tool.name.as_str(), "question");
        let raw = tool.payload.raw_metadata();
        assert!(raw.contains("\"answers\""), "answers synthesized: {raw}");
        assert!(raw.contains("free text"), "custom answer preserved: {raw}");
    }

    #[test]
    fn background_result_rows_become_synthetic_notices() {
        let mut state = RuneTranscriptState::new_empty();
        state.rows = vec![RowData {
            key: "wake-1".to_string(),
            role: "user",
            body: "<background-result kind=\"shell\" id=\"sh_9\" state=\"completed\" command=\"make build\">\nbuild ok\n</background-result>".to_string(),
            at: "2026-12-15T00:00:00Z".to_string(),
            ..RowData::default()
        }];
        let transcript = build_transcript(&state);
        let opencode_kit::model::Message::Notice(notice) = &transcript.messages[0] else {
            panic!("synthetic notice, got {:?}", transcript.messages[0]);
        };
        assert!(
            matches!(&notice.kind, opencode_kit::model::NoticeKind::Finished(f) if !f.subagent),
            "shell finish notice: {:?}",
            notice.kind
        );
    }

    #[test]
    fn shell_background_alias_maps_to_canonical_flag() {
        let mut ev = tool_event("shell");
        ev.args = Some(r#"{"command":"sleep 1","run_in_background":true}"#.to_string());
        ev.metadata = Some(json!({
            "shellID": "sh_9",
            "status": "running",
            "background": true,
            "output": "started",
        }));
        ev.status = ToolStatus::Completed;
        let mut state = RuneTranscriptState::new_empty();
        state.rows = vec![agent_row(vec![segment_tool(ev)])];
        let transcript = build_transcript(&state);
        let opencode_kit::model::Message::Assistant(assistant) = &transcript.messages[0] else {
            panic!("assistant step");
        };
        let opencode_kit::model::Part::Tool(tool) = &assistant.parts[0] else {
            panic!("tool part");
        };
        assert_eq!(tool.payload.summary().command(), Some("sleep 1"));
        assert_eq!(
            tool.payload.summary().input.input_background,
            Some(true),
            "run_in_background renamed to canonical background"
        );
        assert_eq!(tool.payload.summary().meta_background, Some(true));
    }

    #[test]
    fn artifact_run_emits_snapshot_files_and_idle_notice() {
        use crate::chats::{ArtifactFile, ArtifactStatus, RunArtifacts};
        let mut agent = agent_row(vec![]);
        agent.artifacts = Some(RunArtifacts {
            run_id: "run-1".to_string(),
            files: vec![ArtifactFile {
                path: "src/main.rs".to_string(),
                status: ArtifactStatus::Modified,
                additions: 3,
                deletions: 1,
                diff: "@@ -1 +1 @@\n-a\n+b\n".to_string(),
            }],
            total_additions: Some(3),
            total_deletions: Some(1),
            tests_passing: false,
        });
        let mut state = RuneTranscriptState::new_empty();
        state.rows = vec![
            RowData {
                key: "u1".to_string(),
                role: "user",
                body: "edit it".to_string(),
                ..RowData::default()
            },
            agent,
        ];
        let transcript = build_transcript(&state);
        let changed: Vec<&str> = transcript
            .messages
            .iter()
            .filter_map(|m| match m {
                opencode_kit::model::Message::Assistant(a) => Some(a.changed()),
                _ => None,
            })
            .flatten()
            .map(String::as_str)
            .collect();
        assert_eq!(changed, vec!["src/main.rs"], "snapshot.files carried");
        let idle_at = transcript.messages.iter().position(|m| {
            matches!(
                m,
                opencode_kit::model::Message::Notice(n)
                    if n.kind == opencode_kit::model::NoticeKind::Idle
            )
        });
        let assistant_at = transcript.messages.iter().position(
            |m| matches!(m, opencode_kit::model::Message::Assistant(a) if !a.changed().is_empty()),
        );
        assert!(
            idle_at.is_some_and(|idle| assistant_at.is_some_and(|a| idle > a)),
            "idle notice closes the artifact run"
        );
    }
}
