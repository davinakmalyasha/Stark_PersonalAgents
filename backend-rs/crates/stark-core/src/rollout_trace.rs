//! Rollout recording for agent runs.
//!
//! The rollout JSONL file is the canonical trace. `chats.db` stays as a
//! projection for lists and search. Every user turn, assistant message,
//! reasoning burst, tool call, tool result, usage record, compaction, error,
//! and warning is appended as it happens, so a crash or network failure
//! leaves the partial work intact.
//!
//! History reconstruction lives in `crate::history` (upstream
//! `session/history.ts` boundary loading over this ordered record).

use serde_json::{Value, json};
use stark_providers::{ChatMessage, ReasoningPart};
use stark_store::rollout::{
    CompactedPayload, EventMsgPayload, ResponseItemPayload, RolloutItem, RolloutLine,
    RolloutWriter, TokenUsagePayload,
};

/// Rebuilds provider messages from a rollout under the `latest` boundary:
/// the newest completed compaction replaces earlier history, chronological
/// instruction updates replay as system messages, and reasoning is skipped.
#[allow(dead_code)] // exercised by tests; the runner loads entries via history::load_entries
pub fn messages_from_rollout(lines: &[RolloutLine]) -> Vec<ChatMessage> {
    crate::history::to_llm_messages(&crate::history::load_entries(
        lines,
        &crate::history::Boundary::Latest,
        None,
    ))
}

/// Appends an item and records the index row. Failures are logged, never fatal.
pub async fn record(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    item: RolloutItem,
) -> u64 {
    let ordinal = writer.append(item).await.unwrap_or(0);
    let relative = writer.relative_path(store.harness_root());
    let _ = store
        .record_rollout(chat_id, &relative, ordinal as i64, None)
        .await;
    ordinal
}

/// Records a user message; with images the content becomes a part
/// array (`text` + pre-built `image` parts, already externalized
/// by the caller when the media_blob flag is on).
/// `record_user` with the inbox/message id so canonical session history and
/// rewind boundaries use the same identity as the durable inbox delivery.
pub async fn record_user_with_id(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    content: &str,
    image_parts: &[Value],
    metadata: Option<Value>,
    message_id: Option<&str>,
) -> u64 {
    let content = if image_parts.is_empty() {
        Value::String(content.to_string())
    } else {
        let mut parts: Vec<Value> = Vec::new();
        if !content.is_empty() {
            parts.push(json!({"type": "text", "text": content}));
        }
        parts.extend(image_parts.iter().cloned());
        Value::Array(parts)
    };
    record(
        store,
        writer,
        chat_id,
        RolloutItem::ResponseItem {
            payload: ResponseItemPayload::Message {
                id: message_id.map(str::to_string),
                role: "user".to_string(),
                content,
                provider: None,
                model: None,
                stop_reason: None,

                native: None,
            },
            metadata,
        },
    )
    .await
}

pub async fn record_assistant(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    content: &str,
    model: &str,
    stop_reason: Option<String>,
) -> u64 {
    record_assistant_with_id(
        store,
        writer,
        chat_id,
        content,
        model,
        stop_reason,
        None,
        None,
    )
    .await
}

/// `record_assistant` with a caller-minted message id (canonical
/// step events need the assistant id before the record exists).
#[allow(clippy::too_many_arguments)]
pub async fn record_assistant_with_id(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    content: &str,
    model: &str,
    stop_reason: Option<String>,
    message_id: Option<&str>,
    text_native: Option<&stark_providers::NativeContent>,
) -> u64 {
    if content.trim().is_empty() {
        return 0;
    }
    record(
        store,
        writer,
        chat_id,
        RolloutItem::ResponseItem {
            payload: ResponseItemPayload::Message {
                id: message_id.map(str::to_string),
                role: "assistant".to_string(),
                content: Value::String(content.to_string()),
                provider: Some("stark-rs".to_string()),
                model: Some(model.to_string()),
                stop_reason,
                native: text_native.and_then(crate::history::native_payload),
            },
            metadata: None,
        },
    )
    .await
}

/// Records each reasoning part with its flat provider-native replay state.
pub async fn record_reasoning_parts(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    parts: &[ReasoningPart],
) {
    for part in parts {
        if part.text.trim().is_empty() && part.native.is_none() {
            continue;
        }
        record(
            store,
            writer,
            chat_id,
            RolloutItem::ResponseItem {
                payload: ResponseItemPayload::Reasoning {
                    id: None,
                    summary: vec![stark_store::rollout::ReasoningSummary {
                        text: part.text.clone(),
                    }],
                    content: (!part.text.is_empty()).then(|| part.text.clone()),
                    native: part.native.clone(),
                    native_start: part.native_start.clone(),
                    metadata_key: part.metadata_key.clone(),
                    provider: part.provider.clone(),
                    model: part.model.clone(),
                },
                metadata: None,
            },
        )
        .await;
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn record_function_call(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    call_id: &str,
    name: &str,
    arguments: &str,
    custom_header: Option<&str>,
    native: Option<&stark_providers::NativeContent>,
    provider_executed: bool,
    hosted_result: Option<&stark_providers::HostedToolResult>,
) -> u64 {
    record(
        store,
        writer,
        chat_id,
        RolloutItem::ResponseItem {
            payload: ResponseItemPayload::FunctionCall {
                id: None,
                call_id: call_id.to_string(),
                name: name.to_string(),
                arguments: arguments.to_string(),
                custom_header: custom_header.map(str::to_string),
                native: native.and_then(crate::history::native_payload),
                provider_executed,
                hosted_result: hosted_result.map(|result| {
                    Box::new(stark_store::rollout::HostedToolResultPayload {
                        content: result.content.clone(),
                        is_error: result.is_error,
                        result_type: result.result_type.clone(),
                        metadata_key: result.metadata_key.clone(),
                        native: result.native.clone(),
                    })
                }),
            },
            metadata: None,
        },
    )
    .await
}

/// Records a provider-generated compaction part in the assistant transcript.
pub async fn record_compaction_part(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    compaction: &stark_providers::ChatCompaction,
) -> u64 {
    record(
        store,
        writer,
        chat_id,
        RolloutItem::ResponseItem {
            payload: ResponseItemPayload::Compaction {
                provider: compaction.provider.clone(),
                id: compaction.id.clone(),
                text: compaction.text.clone(),
                encrypted: compaction.encrypted.clone(),
            },
            metadata: None,
        },
    )
    .await
}

pub async fn record_function_output(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    call_id: &str,
    name: &str,
    output: &str,
    is_error: bool,
) {
    record(
        store,
        writer,
        chat_id,
        RolloutItem::ResponseItem {
            payload: ResponseItemPayload::FunctionCallOutput {
                call_id: call_id.to_string(),
                name: name.to_string(),
                output: output.to_string(),
                is_error,
            },
            metadata: None,
        },
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
pub async fn record_usage(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    input: u64,
    output: u64,
    cached: Option<u64>,
    cache_write: Option<u64>,
    reasoning: Option<u64>,
    total: Option<u64>,
    cost: Option<f64>,
) {
    record_usage_with_source(
        store,
        writer,
        chat_id,
        input,
        output,
        cached,
        cache_write,
        reasoning,
        total,
        cost,
        None,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
pub async fn record_usage_with_source(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    input: u64,
    output: u64,
    cached: Option<u64>,
    cache_write: Option<u64>,
    reasoning: Option<u64>,
    total: Option<u64>,
    cost: Option<f64>,
    source: Option<&str>,
) {
    record(
        store,
        writer,
        chat_id,
        RolloutItem::TokenUsageRecord {
            payload: TokenUsagePayload {
                input_tokens: input,
                output_tokens: output,
                cached_tokens: cached,
                cache_write_tokens: cache_write,
                reasoning_tokens: reasoning,
                total_tokens: total,
                cost,
                source: source.map(str::to_string),
            },
        },
    )
    .await;
}

pub async fn record_compacted(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    payload: CompactedPayload,
) -> u64 {
    record(store, writer, chat_id, RolloutItem::Compacted { payload }).await
}

/// Chronological instruction update, marked `notice: "instructions"` so the
/// history loader can retire it once a compaction advances the epoch.
pub async fn record_instructions_update(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    content: &str,
    delta: &std::collections::BTreeMap<String, String>,
    ordered_sources: &[String],
) -> u64 {
    record(
        store,
        writer,
        chat_id,
        RolloutItem::ResponseItem {
            payload: ResponseItemPayload::Message {
                id: None,
                role: "system".to_string(),
                content: Value::String(content.to_string()),
                provider: None,
                model: None,
                stop_reason: None,

                native: None,
            },
            metadata: Some(json!({
                "notice": "instructions",
                "instructionSources": ordered_sources,
                "instructionDelta": delta,
            })),
        },
    )
    .await
}

/// Synthetic context discovered mid-run (e.g. instruction files found by
/// walking up from a file the tools touched). Upstream publishes
/// `session.synthetic` with `{instruction: {paths}}` metadata for
/// discovery. Replays as a user message.
pub async fn record_synthetic(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    text: &str,
    description: &str,
    paths: &[String],
) -> u64 {
    let metadata = instruction_metadata(paths);
    record_synthetic_message(store, writer, chat_id, text, Some(description), metadata).await
}

/// Upstream discovery metadata (`{instruction: {paths}}`), absent
/// when no paths were loaded.
pub fn instruction_metadata(paths: &[String]) -> Option<Value> {
    (!paths.is_empty()).then(|| json!({"instruction": {"paths": paths}}))
}

/// Records an upstream `session.synthetic` message (inbox synthetic
/// admission delivered into a run).
pub async fn record_synthetic_message(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    text: &str,
    description: Option<&str>,
    metadata: Option<Value>,
) -> u64 {
    record(
        store,
        writer,
        chat_id,
        RolloutItem::EventMsg {
            payload: EventMsgPayload::Synthetic {
                text: text.to_string(),
                description: description.map(str::to_string),
                metadata,
            },
        },
    )
    .await
}

pub async fn record_error(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    message: &str,
    code: Option<&str>,
) {
    record(
        store,
        writer,
        chat_id,
        RolloutItem::EventMsg {
            payload: EventMsgPayload::Error {
                message: message.to_string(),
                code: code.map(str::to_string),
            },
        },
    )
    .await;
}

pub async fn record_warning(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    message: &str,
) {
    record(
        store,
        writer,
        chat_id,
        RolloutItem::EventMsg {
            payload: EventMsgPayload::Warning {
                message: message.to_string(),
            },
        },
    )
    .await;
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

pub async fn record_agent_context(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    agent_key: &str,
    agent_hash: &str,
) {
    record(
        store,
        writer,
        chat_id,
        RolloutItem::EventMsg {
            payload: EventMsgPayload::AgentContext {
                agent_key: agent_key.to_string(),
                agent_hash: agent_hash.to_string(),
            },
        },
    )
    .await;
}

pub async fn record_turn_started(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    turn_id: &str,
    model: &str,
) {
    record(
        store,
        writer,
        chat_id,
        RolloutItem::EventMsg {
            payload: EventMsgPayload::TurnStarted {
                turn_id: turn_id.to_string(),
                root_turn_id: None,
                started_at: Some(now_secs()),
            },
        },
    )
    .await;
    // Turn context is a separate item so resume can find the model.
    record(
        store,
        writer,
        chat_id,
        RolloutItem::TurnContext {
            payload: stark_store::rollout::TurnContextPayload {
                turn_id: turn_id.to_string(),
                model: Some(model.to_string()),
            },
        },
    )
    .await;
}

pub async fn record_turn_complete(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    turn_id: &str,
    last_message: Option<&str>,
    error: Option<(String, Option<String>)>,
) {
    record(
        store,
        writer,
        chat_id,
        RolloutItem::EventMsg {
            payload: EventMsgPayload::TurnComplete {
                turn_id: turn_id.to_string(),
                last_agent_message: last_message.map(str::to_string),
                error: error.map(|(message, code)| stark_store::rollout::TurnErrorDetails {
                    message,
                    code,
                }),
                started_at: None,
                completed_at: Some(now_secs()),
            },
        },
    )
    .await;
}

pub async fn record_turn_aborted(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    turn_id: Option<&str>,
    reason: &str,
    error: Option<(String, Option<String>)>,
) {
    record(
        store,
        writer,
        chat_id,
        RolloutItem::EventMsg {
            payload: EventMsgPayload::TurnAborted {
                turn_id: turn_id.map(str::to_string),
                reason: reason.to_string(),
                error: error.map(|(message, code)| stark_store::rollout::TurnErrorDetails {
                    message,
                    code,
                }),
                started_at: None,
                completed_at: Some(now_secs()),
            },
        },
    )
    .await;
}

pub async fn record_idle(
    store: &stark_store::ChatStore,
    writer: &mut RolloutWriter,
    chat_id: &str,
    outcome: stark_store::rollout::IdleOutcome,
    error: Option<stark_store::rollout::CompactionErrorPayload>,
) {
    record(
        store,
        writer,
        chat_id,
        RolloutItem::EventMsg {
            payload: EventMsgPayload::Idle {
                outcome,
                error: error.map(Box::new),
            },
        },
    )
    .await;
}

/// Metadata stored on the `chats.db` projection so reloads show the trace.
pub fn projection_metadata(thinking: &str, segments: &[Value], stopped: bool) -> Value {
    let mut metadata = json!({});
    if !thinking.trim().is_empty() {
        metadata["thinking"] = Value::String(thinking.to_string());
    }
    if !segments.is_empty() {
        metadata["liveTimeline"] = Value::Array(segments.to_vec());
    }
    if stopped {
        metadata["stopped"] = Value::Bool(true);
    }
    metadata
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollout_messages_skip_reasoning_and_events() {
        let lines = vec![
            RolloutLine {
                timestamp: "t0".to_string(),
                ordinal: Some(0),
                item: RolloutItem::SessionMeta {
                    payload: stark_store::rollout::SessionMetaPayload {
                        session_id: "c".to_string(),
                        id: "c".to_string(),
                        timestamp: "t0".to_string(),
                        cwd: "%PROJECTS_ROOT%/api".to_string(),
                        workspace_id: "ws-1".to_string(),
                        rel: Some("api".to_string()),
                        model: None,
                        provider: None,
                        originator: None,
                    },
                },
            },
            RolloutLine {
                timestamp: "t1".to_string(),
                ordinal: Some(1),
                item: RolloutItem::ResponseItem {
                    payload: ResponseItemPayload::Message {
                        id: None,
                        role: "user".to_string(),
                        content: Value::String("hi".to_string()),
                        provider: None,
                        model: None,
                        stop_reason: None,

                        native: None,
                    },
                    metadata: None,
                },
            },
            RolloutLine {
                timestamp: "t2".to_string(),
                ordinal: Some(2),
                item: RolloutItem::ResponseItem {
                    payload: ResponseItemPayload::Reasoning {
                        id: None,
                        summary: vec![stark_store::rollout::ReasoningSummary {
                            text: "thinking".to_string(),
                        }],
                        content: None,
                        native: None,
                        native_start: None,
                        metadata_key: None,
                        provider: None,
                        model: None,
                    },
                    metadata: None,
                },
            },
        ];
        let messages = messages_from_rollout(&lines);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, "user");
    }

    #[test]
    fn compaction_replaces_earlier_history() {
        let lines = vec![
            RolloutLine {
                timestamp: "t0".to_string(),
                ordinal: Some(0),
                item: RolloutItem::ResponseItem {
                    payload: ResponseItemPayload::Message {
                        id: None,
                        role: "user".to_string(),
                        content: Value::String("old".to_string()),
                        provider: None,
                        model: None,
                        stop_reason: None,

                        native: None,
                    },
                    metadata: None,
                },
            },
            RolloutLine {
                timestamp: "t1".to_string(),
                ordinal: Some(1),
                item: RolloutItem::Compacted {
                    payload: CompactedPayload {
                        summary: "summary".to_string(),
                        status: "completed".to_string(),
                        retained_tail: Vec::new(),
                        ..Default::default()
                    },
                },
            },
            RolloutLine {
                timestamp: "t2".to_string(),
                ordinal: Some(2),
                item: RolloutItem::ResponseItem {
                    payload: ResponseItemPayload::Message {
                        id: None,
                        role: "user".to_string(),
                        content: Value::String("new".to_string()),
                        provider: None,
                        model: None,
                        stop_reason: None,

                        native: None,
                    },
                    metadata: None,
                },
            },
        ];
        let messages = messages_from_rollout(&lines);
        assert_eq!(messages.len(), 2);
        assert!(
            messages[0]
                .content
                .as_deref()
                .unwrap_or("")
                .contains("summary")
        );
    }

    #[test]
    fn custom_header_survives_rollout_replay() {
        let mut call = call_line("call-1", "execute");
        if let RolloutItem::ResponseItem {
            payload: ResponseItemPayload::FunctionCall { custom_header, .. },
            ..
        } = &mut call.item
        {
            *custom_header = Some("// @options: { \"timeout\" : 1}".to_string());
        }
        let messages = messages_from_rollout(&[call, output_line("call-1", "execute", "ok")]);
        let calls = messages
            .iter()
            .flat_map(|message| message.tool_calls.iter().flatten())
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].custom_header.as_deref(),
            Some("// @options: { \"timeout\" : 1}")
        );
    }

    #[test]
    fn dangling_tool_call_is_resumable() {
        let call = RolloutLine {
            timestamp: "t0".to_string(),
            ordinal: Some(0),
            item: RolloutItem::ResponseItem {
                payload: ResponseItemPayload::FunctionCall {
                    id: None,
                    call_id: "call-1".to_string(),
                    name: "read_file".to_string(),
                    arguments: "{}".to_string(),
                    custom_header: None,

                    native: None,
                    provider_executed: false,
                    hosted_result: None,
                },
                metadata: None,
            },
        };
        let output = RolloutLine {
            timestamp: "t1".to_string(),
            ordinal: Some(1),
            item: RolloutItem::ResponseItem {
                payload: ResponseItemPayload::FunctionCallOutput {
                    call_id: "call-1".to_string(),
                    name: "read_file".to_string(),
                    output: "ok".to_string(),
                    is_error: false,
                },
                metadata: None,
            },
        };
        // Matched pair survives.
        let messages = messages_from_rollout(&[call.clone(), output.clone()]);
        assert!(
            messages
                .iter()
                .any(|m| m.tool_call_id.as_deref() == Some("call-1"))
        );

        // Trailing call without output is dropped so the provider never sees
        // an unanswered tool call.
        let dangling = RolloutLine {
            timestamp: "t2".to_string(),
            ordinal: Some(2),
            item: RolloutItem::ResponseItem {
                payload: ResponseItemPayload::FunctionCall {
                    id: None,
                    call_id: "call-2".to_string(),
                    name: "read_file".to_string(),
                    arguments: "{}".to_string(),
                    custom_header: None,

                    native: None,
                    provider_executed: false,
                    hosted_result: None,
                },
                metadata: None,
            },
        };
        let messages = messages_from_rollout(&[call.clone(), output.clone(), dangling]);
        // The call is preserved and a synthetic result is attached so the
        // provider accepts the history and the model can re-issue the work.
        assert!(messages.iter().any(|m| {
            m.tool_calls
                .as_ref()
                .is_some_and(|calls| calls.iter().any(|c| c.id == "call-2"))
        }));
        assert!(messages.iter().any(|m| {
            m.tool_call_id.as_deref() == Some("call-2")
                && m.content
                    .as_deref()
                    .is_some_and(|content| content.contains("interrupted"))
        }));
    }

    fn call_line(call_id: &str, name: &str) -> RolloutLine {
        RolloutLine {
            timestamp: "t".to_string(),
            ordinal: Some(0),
            item: RolloutItem::ResponseItem {
                payload: ResponseItemPayload::FunctionCall {
                    id: None,
                    call_id: call_id.to_string(),
                    name: name.to_string(),
                    arguments: "{}".to_string(),
                    custom_header: None,

                    native: None,
                    provider_executed: false,
                    hosted_result: None,
                },
                metadata: None,
            },
        }
    }

    fn output_line(call_id: &str, name: &str, output: &str) -> RolloutLine {
        RolloutLine {
            timestamp: "t".to_string(),
            ordinal: Some(1),
            item: RolloutItem::ResponseItem {
                payload: ResponseItemPayload::FunctionCallOutput {
                    call_id: call_id.to_string(),
                    name: name.to_string(),
                    output: output.to_string(),
                    is_error: false,
                },
                metadata: None,
            },
        }
    }

    #[test]
    fn accepted_output_without_later_inference_is_kept() {
        // Codex parity: an accepted output that never appears in a later
        // inference request must still replay (it is the latest evidence).
        let lines = vec![
            call_line("call-1", "read"),
            output_line("call-1", "read", "data"),
        ];
        let messages = messages_from_rollout(&lines);
        assert!(messages.iter().any(|m| {
            m.tool_call_id.as_deref() == Some("call-1") && m.content.as_deref() == Some("data")
        }));
    }

    #[test]
    fn identical_outputs_with_distinct_ids_are_all_kept() {
        // Pairing is by call id, never by content: two calls returning the
        // same body replay as two tool messages.
        let lines = vec![
            call_line("call-1", "read"),
            call_line("call-2", "read"),
            output_line("call-1", "read", "same"),
            output_line("call-2", "read", "same"),
        ];
        let messages = messages_from_rollout(&lines);
        let outputs: Vec<&ChatMessage> = messages
            .iter()
            .filter(|m| m.tool_call_id.is_some())
            .collect();
        assert_eq!(outputs.len(), 2);
        assert!(
            outputs
                .iter()
                .any(|m| m.tool_call_id.as_deref() == Some("call-1"))
        );
        assert!(
            outputs
                .iter()
                .any(|m| m.tool_call_id.as_deref() == Some("call-2"))
        );
    }

    #[test]
    fn trimmed_output_replays_verbatim() {
        let lines = vec![
            call_line("call-1", "read"),
            output_line("call-1", "read", "  padded\n"),
        ];
        let messages = messages_from_rollout(&lines);
        assert!(messages.iter().any(|m| {
            m.tool_call_id.as_deref() == Some("call-1")
                && m.content.as_deref() == Some("  padded\n")
        }));
    }

    #[test]
    fn orphan_output_without_call_is_dropped() {
        // An output with no matching call would make the provider reject
        // the request; drop it instead of replaying an orphan.
        let lines = vec![output_line("ghost", "read", "data")];
        let messages = messages_from_rollout(&lines);
        assert!(!messages.iter().any(|m| m.tool_call_id.is_some()));
    }

    #[test]
    fn retained_tail_images_replay() {
        // A retained-tail entry carrying images rebuilds a message with its
        // ImageParts, so visuals survive compaction and restarts.
        let entry = json!({
            "type": "message",
            "role": "user",
            "content": "look",
            "images": [{"url": "data:image/png;base64,abc", "note": "screen"}],
        });
        let lines = vec![RolloutLine {
            timestamp: "t0".to_string(),
            ordinal: Some(0),
            item: RolloutItem::Compacted {
                payload: CompactedPayload {
                    summary: "s".to_string(),
                    retained_tail: vec![entry],
                    ..Default::default()
                },
            },
        }];
        let messages = messages_from_rollout(&lines);
        assert!(
            messages
                .iter()
                .any(|m| m.images.iter().any(|image| image.note == "screen")),
            "{messages:?}"
        );
    }
}
