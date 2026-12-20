//! Session history loading and provider-message lowering.
//!
//! A port of upstream `vendor/opencode/packages/core/src/session/history.ts`
//! (boundary selection over the ordered store) and
//! `runner/to-llm-message.ts` (typed messages → provider messages), adapted
//! to Stark's canonical store: the per-chat rollout JSONL is the ordered
//! session record (ordinal = seq), so history folds over rollout lines
//! instead of SQL rows.
//
//! Assistant reasoning parts retain flat provider-native replay metadata
//! (`native`, scoped by producing provider/model/metadata key) as upstream
//! `SessionMessage.AssistantReasoning.native` does. Dangling tool calls get a
//! synthesized interrupted result so OpenAI-format providers accept the
//! transcript (upstream drops unran calls on a cut tail instead).

use serde_json::{Value, json};
use stark_providers::{
    ChatCompaction, ChatMessage, HostedToolResult, ImagePart, NativeContent, ReasoningPart,
    ToolCall, js_json,
};
use stark_store::rollout::{
    EventMsgPayload, ResponseItemPayload, RolloutItem, RolloutLine, TokenUsagePayload,
};

/// Prompt token counts for one assistant step, upstream `Tokens` shape
/// (`input` excludes cache reads/writes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tokens {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: u64,
}

impl Tokens {
    pub fn prompt_tokens(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }
    pub fn total(&self) -> u64 {
        self.prompt_tokens() + self.output + self.reasoning
    }
    pub fn add(&self, other: &Tokens) -> Tokens {
        Tokens {
            input: self.input + other.input,
            cache_read: self.cache_read + other.cache_read,
            cache_write: self.cache_write + other.cache_write,
            output: self.output + other.output,
            reasoning: self.reasoning + other.reasoning,
        }
    }
    /// From a provider usage report, where `input_tokens` includes cache reads
    /// and writes (OpenAI `prompt_tokens` semantics).
    pub fn from_provider(
        input: u64,
        cached: u64,
        cache_write: u64,
        output: u64,
        reasoning: u64,
    ) -> Self {
        let cached = cached.min(input);
        let cache_write = cache_write.min(input.saturating_sub(cached));
        Self {
            input: input.saturating_sub(cached).saturating_sub(cache_write),
            cache_read: cached,
            cache_write,
            output,
            reasoning,
        }
    }
    pub fn from_rollout(payload: &TokenUsagePayload) -> Self {
        Self::from_provider(
            payload.input_tokens,
            payload.cached_tokens.unwrap_or(0),
            payload.cache_write_tokens.unwrap_or(0),
            payload.output_tokens,
            payload.reasoning_tokens.unwrap_or(0),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelRef {
    pub provider_id: String,
    pub id: String,
    pub variant: Option<String>,
}

impl ModelRef {
    /// Parses a Stark model string (`provider/id[#variant]`); bare
    /// ids keep the legacy `stark-rs` provider placeholder so
    /// pre-qualification rollouts reload identically.
    pub fn parse(value: &str) -> Self {
        let (main, variant) = match value.split_once('#') {
            Some((main, variant)) if !variant.is_empty() => (main, Some(variant.to_string())),
            _ => (value, None),
        };
        match main.split_once('/') {
            Some((provider, id)) => Self {
                provider_id: provider.to_string(),
                id: id.to_string(),
                variant,
            },
            None => Self {
                provider_id: "stark-rs".to_string(),
                id: main.to_string(),
                variant,
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Call {
    pub id: String,
    pub name: String,
    /// Raw arguments JSON text as the model emitted it.
    pub input: String,
    pub output: Option<String>,
    pub is_error: bool,
    pub header: Option<String>,
    pub native: Option<NativeContent>,
    /// True when the provider executed this call (hosted/server tools).
    pub provider_executed: bool,
    /// Provider-executed result replayed inline in the assistant message.
    pub hosted_result: Option<Box<HostedToolResult>>,
}

/// Converts provider-native part state to its rollout representation.
pub(crate) fn native_payload(
    native: &NativeContent,
) -> Option<stark_store::rollout::ProviderNativePayload> {
    let value = native.native.clone()?;
    Some(stark_store::rollout::ProviderNativePayload {
        native: value,
        provider: native.provider.clone(),
        model: native.model.clone(),
        metadata_key: native.metadata_key.clone(),
    })
}

pub(crate) fn native_content(
    payload: &stark_store::rollout::ProviderNativePayload,
) -> NativeContent {
    NativeContent {
        native: Some(payload.native.clone()),
        provider: payload.provider.clone(),
        model: payload.model.clone(),
        metadata_key: payload.metadata_key.clone(),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompactionEntry {
    pub status: String,
    pub reason: String,
    pub summary: String,
    pub keep_id: Option<String>,
    /// Verbatim recent text: rebuilt from `keep_id` by the loader, or the
    /// stored text of legacy compactions written before the reference.
    pub recent: Option<String>,
    pub model: Option<ModelRef>,
    pub tokens: Option<Tokens>,
    pub error: Option<(String, String)>,
    pub subagents: Vec<Value>,
    pub background: Vec<Value>,
    pub native: Option<Value>,
}

impl CompactionEntry {
    pub fn is_native(&self) -> bool {
        self.status == "completed" && self.native.is_some()
    }
    pub fn kept_recent(&self) -> &str {
        self.recent.as_deref().unwrap_or("")
    }
}

#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)] // entries are cloned wholesale for compaction loads; boxing the assistant variant would churn every match site
pub enum EntryKind {
    User {
        text: String,
        images: Vec<ImagePart>,
    },
    Assistant {
        text: String,
        calls: Vec<Call>,
        /// Ordered reasoning parts with provider-native replay state.
        reasoning: Vec<ReasoningPart>,
        /// Native replay state for the flattened text content.
        text_native: Option<NativeContent>,
        tokens: Option<Tokens>,
        model: Option<ModelRef>,
        agent: Option<String>,
        errored: bool,
    },
    System {
        text: String,
        /// Chronological instruction update (`metadata.notice == "instructions"` upstream).
        instructions_notice: bool,
    },
    Synthetic {
        text: String,
        description: String,
        paths: Vec<String>,
        /// Message metadata (upstream `metadata`, e.g. `source: "automation"`
        /// or `source: "goal"` markers).
        metadata: Option<Value>,
    },
    Compaction(CompactionEntry),
    /// In-band provider compaction part in an assistant message.
    CompactionPart(Box<ChatCompaction>),
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub id: String,
    pub seq: i64,
    pub kind: EntryKind,
    /// Creation time (epoch millis) when the store recorded it; 0 when
    /// unknown (in-run entries set it, legacy rows parse from rollout).
    pub time_ms: i64,
    /// Sender session id from message metadata `sessionOrigin.sessionID`
    /// (upstream cross-session `notice` hook; `None` otherwise).
    pub origin: Option<String>,
}

/// Decodes `sessionOrigin.sessionID` from message metadata
/// (upstream `Schema.decodeUnknownOption(Origin)`).
pub fn origin_from_metadata(metadata: Option<&Value>) -> Option<String> {
    metadata.and_then(stark_tools::opencode_tools::session_origin)
}

/// Prepends the upstream cross-session origin notice before a user message
/// delivered from another session (upstream `notice` hook, always active
/// now that the session_tools flag is gone).
pub fn push_origin_notice(messages: &mut Vec<ChatMessage>, origin: Option<&str>) {
    let Some(origin) = origin.filter(|origin| !origin.is_empty()) else {
        return;
    };
    messages.push(ChatMessage::user(
        stark_tools::opencode_tools::session_origin_notice(origin),
    ));
}

impl Entry {
    pub fn is_user(&self) -> bool {
        matches!(self.kind, EntryKind::User { .. })
    }

    /// Upstream compaction `isTaskInput`: user messages plus synthetic
    /// automation wake notices (`metadata.source === "automation"`), which
    /// count as user input when choosing the recent verbatim window.
    pub fn is_task_input(&self) -> bool {
        self.is_user()
            || matches!(
                &self.kind,
                EntryKind::Synthetic { metadata: Some(metadata), .. }
                    if metadata.get("source").and_then(Value::as_str) == Some("automation")
            )
    }
    pub fn is_system(&self) -> bool {
        matches!(self.kind, EntryKind::System { .. })
    }
    pub fn compaction(&self) -> Option<&CompactionEntry> {
        match &self.kind {
            EntryKind::Compaction(compaction) => Some(compaction),
            _ => None,
        }
    }
}

/// Which completed compactions bound a history read (upstream
/// `history.ts` `Boundary`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Boundary {
    /// Model-neutral readers: any completed compaction bounds, native too.
    Latest,
    /// The original transcript: local summaries bound, native never does.
    Local,
    /// Only compactions this model can replay bind.
    Model(ModelRef),
}

fn is_internal_followup_text(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("[DELEGATION RESULT]")
        || trimmed.starts_with("[AGENT RESULT]")
        || trimmed.starts_with("[GROUP RESULT]")
}

/// Image parts of a rollout user message content array (externalized
/// `media:{hash}` refs or inline data URLs, optionally with mime).
fn content_image_parts(content: &Value) -> Vec<ImagePart> {
    let Value::Array(blocks) = content else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter_map(|block| {
            if block.get("type").and_then(Value::as_str) != Some("image") {
                return None;
            }
            Some(ImagePart {
                url: block
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                // Label fallback carries the mime so unavailable-media
                // text matches upstream's no-name form.
                note: block
                    .get("note")
                    .and_then(Value::as_str)
                    .filter(|note| !note.is_empty())
                    .or_else(|| block.get("mime").and_then(Value::as_str))
                    .unwrap_or_default()
                    .to_string(),
                mime_type: block
                    .get("mime")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                native: None,
            })
        })
        .collect()
}

/// Restores inline media for externalized user images (upstream
/// `SessionBlob.hydrate`): `media:{hash}` urls become data URLs from
/// the blob store; missing blobs read as `[media unavailable: …]`
/// text (upstream unavailableFile semantics, name from the part note).
pub async fn hydrate_entry_images(store: &stark_store::ChatStore, entries: &mut [Entry]) {
    use base64::Engine;
    for entry in entries.iter_mut() {
        let EntryKind::User { images, .. } = &mut entry.kind else {
            continue;
        };
        for image in images.iter_mut() {
            let Some(hash) = image.url.strip_prefix("media:").map(str::to_string) else {
                continue;
            };
            match store.get_blob(&hash).await {
                Ok(Some(blob)) => {
                    image.url = format!(
                        "data:{};base64,{}",
                        blob.mime,
                        base64::engine::general_purpose::STANDARD.encode(&blob.data)
                    );
                }
                _ => {
                    let label = if image.note.is_empty() {
                        "media".to_string()
                    } else {
                        image.note.clone()
                    };
                    image.url = format!(
                        "data:text/plain;base64,{}",
                        base64::engine::general_purpose::STANDARD
                            .encode(format!("[media unavailable: {label}]").as_bytes())
                    );
                }
            }
        }
    }
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            let mut out = String::new();
            for block in blocks {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    out.push_str(text);
                } else if let Some(text) = block.get("content").and_then(Value::as_str) {
                    out.push_str(text);
                }
            }
            out
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Folds rollout lines into ordered entries. Usage records attach to the
/// next assistant entry (the provider reports usage before the assistant
/// message is persisted); function calls and their outputs fold into the
/// assistant entry that carries them.
pub fn entries_from_rollout(lines: &[RolloutLine]) -> Vec<Entry> {
    let mut entries: Vec<Entry> = Vec::new();
    let mut pending_usage: Option<Tokens> = None;
    let mut current_model: Option<String> = None;
    let mut pending_running_seq: Option<i64> = None;
    let mut pending_shells: std::collections::HashMap<String, (String, bool)> =
        std::collections::HashMap::new();
    let mut current_agent: Option<String> = None;
    let mut assistant_open = false;
    let mut pending_reasoning: Vec<ReasoningPart> = Vec::new();

    #[allow(clippy::too_many_arguments)]
    fn take_assistant(
        entries: &mut Vec<Entry>,
        seq: i64,
        time_ms: i64,
        model: Option<ModelRef>,
        agent: &Option<String>,
        pending: &mut Option<Tokens>,
        reasoning: &mut Vec<ReasoningPart>,
        text_native: Option<NativeContent>,
    ) {
        let entry = Entry {
            id: format!("m{seq}"),
            seq,
            time_ms,
            origin: None,
            kind: EntryKind::Assistant {
                text: String::new(),
                calls: Vec::new(),
                reasoning: std::mem::take(reasoning),
                text_native,
                tokens: pending.take(),
                model,
                agent: agent.clone(),
                errored: false,
            },
        };
        entries.push(entry);
    }

    for (index, line) in lines.iter().enumerate() {
        let seq = line.ordinal.unwrap_or(index as u64) as i64;
        let time_ms = parse_timestamp_ms(&line.timestamp);
        match &line.item {
            RolloutItem::SessionMeta { payload } => {
                if let Some(model) = &payload.model {
                    current_model = Some(model.clone());
                }
            }
            RolloutItem::TurnContext { payload } => {
                if let Some(model) = &payload.model {
                    current_model = Some(model.clone());
                }
            }
            RolloutItem::EventMsg { payload } => {
                if let EventMsgPayload::AgentContext { agent_key, .. } = payload {
                    current_agent = Some(agent_key.clone());
                } else if let EventMsgPayload::Synthetic {
                    text,
                    description,
                    metadata,
                } = payload
                {
                    // Upstream runner/to-llm-message.ts replays a
                    // synthetic message as a user message.
                    assistant_open = false;
                    pending_reasoning.clear();
                    entries.push(Entry {
                        id: format!("m{seq}"),
                        seq,
                        time_ms,
                        origin: origin_from_metadata(metadata.as_ref()),
                        kind: EntryKind::Synthetic {
                            text: text.clone(),
                            description: description.clone().unwrap_or_default(),
                            paths: metadata
                                .as_ref()
                                .map(synthetic_instruction_paths)
                                .unwrap_or_default(),
                            metadata: metadata.clone(),
                        },
                    });
                } else if let EventMsgPayload::Skill { text, .. } = payload {
                    // Upstream runner/to-llm-message.ts replays a
                    // skill activation as a user message.
                    assistant_open = false;
                    pending_reasoning.clear();
                    entries.push(Entry {
                        id: format!("m{seq}"),
                        seq,
                        time_ms,
                        origin: None,
                        kind: EntryKind::User {
                            text: text.clone(),
                            images: Vec::new(),
                        },
                    });
                } else if let EventMsgPayload::ShellStarted {
                    shell_id,
                    command,
                    metadata,
                    ..
                } = payload
                {
                    let background = metadata
                        .as_ref()
                        .and_then(|meta| meta.get("background"))
                        .and_then(Value::as_bool)
                        == Some(true);
                    pending_shells.insert(shell_id.clone(), (command.clone(), background));
                } else if let EventMsgPayload::ShellEnded {
                    shell_id, output, ..
                } = payload
                {
                    // Upstream to-llm raises non-background shells
                    // as a user message; background shells enter
                    // once via their completion notice instead.
                    if let Some((command, false)) = pending_shells.remove(shell_id) {
                        assistant_open = false;
                        pending_reasoning.clear();
                        entries.push(Entry {
                            id: format!("m{seq}"),
                            seq,
                            time_ms,
                            origin: None,
                            kind: EntryKind::User {
                                text: format!(
                                    "The following shell command was executed by the user:\n\nCommand:\n{command}\n\nOutput:\n{}",
                                    output.as_deref().unwrap_or_default()
                                ),
                                images: Vec::new(),
                            },
                        });
                    }
                } else if let EventMsgPayload::LocationSwitched { directory, .. } = payload
                    && !directory.is_empty()
                {
                    // Upstream runner/to-llm-message.ts replays a
                    // location switch as a user message.
                    assistant_open = false;
                    pending_reasoning.clear();
                    entries.push(Entry {
                        id: format!("m{seq}"),
                        seq,
                        time_ms,
                        origin: None,
                        kind: EntryKind::User {
                            text: format!("The working directory has been changed to {directory}."),
                            images: Vec::new(),
                        },
                    });
                }
            }
            RolloutItem::TokenUsageRecord { payload } => {
                pending_usage = Some(Tokens::from_rollout(payload));
            }
            RolloutItem::Compacted { payload } => {
                if payload.status == "running" {
                    // Running markers fold into their terminal
                    // record; they never bound history themselves.
                    pending_running_seq = Some(seq);
                    continue;
                }
                let entry_id = payload
                    .input_id
                    .clone()
                    .unwrap_or_else(|| format!("m{}", pending_running_seq.take().unwrap_or(seq)));
                assistant_open = false;
                pending_reasoning.clear();
                let compaction = CompactionEntry {
                    status: payload.status.clone(),
                    reason: payload.reason.clone(),
                    summary: payload.summary.clone(),
                    keep_id: payload.keep_id.clone(),
                    recent: payload.recent.clone(),
                    model: payload.model.clone().map(|s| ModelRef::parse(&s)),
                    tokens: match (
                        payload.input_tokens,
                        payload.output_tokens,
                        payload.reasoning_tokens,
                        payload.cache_read_tokens,
                        payload.cache_write_tokens,
                    ) {
                        (Some(input), Some(output), reasoning, cache_read, cache_write) => {
                            Some(Tokens {
                                input,
                                cache_read: cache_read.unwrap_or(0),
                                cache_write: cache_write.unwrap_or(0),
                                output,
                                reasoning: reasoning.unwrap_or(0),
                            })
                        }
                        _ => None,
                    },
                    error: payload
                        .error
                        .as_ref()
                        .map(|error| (error.ty.clone(), error.message.clone())),
                    subagents: payload
                        .metadata
                        .as_ref()
                        .and_then(|meta| meta.get("subagents"))
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                    background: payload
                        .metadata
                        .as_ref()
                        .and_then(|meta| meta.get("background"))
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                    native: payload.native.clone(),
                };
                entries.push(Entry {
                    id: entry_id,
                    seq,
                    time_ms,
                    origin: None,
                    kind: EntryKind::Compaction(compaction),
                });
                // Legacy compactions stored their retained tail verbatim;
                // replay those entries after the checkpoint.
                for (tail_index, tail) in payload.retained_tail.iter().enumerate() {
                    if let Some(entry) = entry_from_value(tail, seq, tail_index) {
                        entries.push(entry);
                    }
                }
            }
            RolloutItem::ResponseItem { payload, metadata } => {
                let synthetic = metadata
                    .as_ref()
                    .and_then(|meta| meta.get("synthetic"))
                    .cloned();
                let instructions_notice = metadata
                    .as_ref()
                    .and_then(|meta| meta.get("notice"))
                    .and_then(Value::as_str)
                    == Some("instructions");
                match payload {
                    ResponseItemPayload::Compaction {
                        provider,
                        id,
                        text,
                        encrypted,
                    } => {
                        assistant_open = false;
                        pending_reasoning.clear();
                        entries.push(Entry {
                            id: format!("m{seq}"),
                            seq,
                            time_ms,
                            origin: origin_from_metadata(metadata.as_ref()),
                            kind: EntryKind::CompactionPart(Box::new(ChatCompaction {
                                provider: provider.clone(),
                                id: id.clone(),
                                text: text.clone(),
                                encrypted: encrypted.clone(),
                            })),
                        });
                    }
                    ResponseItemPayload::Message {
                        role,
                        content,
                        provider,
                        model,
                        native,
                        ..
                    } => {
                        let text = content_text(content);
                        let incoming_native = native.as_ref().map(native_content);
                        match role.as_str() {
                            "user" => {
                                assistant_open = false;
                                pending_reasoning.clear();
                                if is_internal_followup_text(&text) {
                                    continue;
                                }
                                entries.push(Entry {
                                    id: format!("m{seq}"),
                                    seq,
                                    time_ms,
                                    origin: origin_from_metadata(metadata.as_ref()),
                                    kind: EntryKind::User {
                                        text,
                                        images: content_image_parts(content),
                                    },
                                });
                            }
                            "system" => {
                                assistant_open = false;
                                pending_reasoning.clear();
                                if let Some(synthetic) = synthetic {
                                    entries.push(Entry {
                                        id: format!("m{seq}"),
                                        seq,
                                        time_ms,
                                        origin: origin_from_metadata(metadata.as_ref()),
                                        kind: EntryKind::Synthetic {
                                            description: synthetic
                                                .get("description")
                                                .and_then(Value::as_str)
                                                .unwrap_or_default()
                                                .to_string(),
                                            paths: synthetic
                                                .get("paths")
                                                .and_then(Value::as_array)
                                                .map(|paths| {
                                                    paths
                                                        .iter()
                                                        .filter_map(Value::as_str)
                                                        .map(str::to_string)
                                                        .collect()
                                                })
                                                .unwrap_or_default(),
                                            metadata: metadata.clone(),
                                            text,
                                        },
                                    });
                                } else if !text.is_empty() {
                                    entries.push(Entry {
                                        id: format!("m{seq}"),
                                        seq,
                                        time_ms,
                                        origin: None,
                                        kind: EntryKind::System {
                                            text,
                                            instructions_notice,
                                        },
                                    });
                                }
                            }
                            "assistant" => {
                                let model_ref = ModelRef {
                                    provider_id: provider
                                        .clone()
                                        .unwrap_or_else(|| "stark-rs".to_string()),
                                    id: model
                                        .clone()
                                        .or_else(|| current_model.clone())
                                        .unwrap_or_default(),
                                    variant: None,
                                };
                                let needs_new = !assistant_open
                                    || matches!(
                                        entries.last().map(|entry| &entry.kind),
                                        Some(EntryKind::Assistant { calls, .. }) if !calls.is_empty()
                                    );
                                if needs_new {
                                    take_assistant(
                                        &mut entries,
                                        seq,
                                        time_ms,
                                        Some(model_ref.clone()),
                                        &current_agent,
                                        &mut pending_usage,
                                        &mut pending_reasoning,
                                        incoming_native.clone(),
                                    );
                                    assistant_open = true;
                                }
                                if let EntryKind::Assistant {
                                    text: entry_text,
                                    model: entry_model,
                                    text_native: entry_text_native,
                                    ..
                                } = &mut entries.last_mut().expect("assistant").kind
                                {
                                    if entry_text.is_empty() {
                                        *entry_text = text;
                                    } else {
                                        entry_text.push_str(&text);
                                    }
                                    if entry_model.is_none() {
                                        *entry_model = Some(model_ref);
                                    }
                                    if entry_text_native.is_none() && incoming_native.is_some() {
                                        *entry_text_native = incoming_native;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    ResponseItemPayload::FunctionCall {
                        call_id,
                        name,
                        arguments,
                        custom_header,
                        native,
                        provider_executed,
                        hosted_result,
                        ..
                    } => {
                        let needs_new = !assistant_open
                            || !matches!(
                                entries.last().map(|entry| &entry.kind),
                                Some(EntryKind::Assistant { .. })
                            );
                        if needs_new {
                            let model_ref = current_model.clone().map(|id| ModelRef {
                                provider_id: "stark-rs".to_string(),
                                id,
                                variant: None,
                            });
                            take_assistant(
                                &mut entries,
                                seq,
                                time_ms,
                                model_ref,
                                &current_agent,
                                &mut pending_usage,
                                &mut pending_reasoning,
                                None,
                            );
                            assistant_open = true;
                        }
                        if let EntryKind::Assistant { calls, .. } =
                            &mut entries.last_mut().expect("assistant").kind
                        {
                            calls.push(Call {
                                id: call_id.clone(),
                                name: name.clone(),
                                input: arguments.clone(),
                                output: None,
                                is_error: false,
                                header: custom_header.clone(),
                                native: native.as_ref().map(native_content),
                                provider_executed: *provider_executed,
                                hosted_result: hosted_result.as_ref().map(|result| {
                                    Box::new(HostedToolResult {
                                        content: result.content.clone(),
                                        is_error: result.is_error,
                                        result_type: result.result_type.clone(),
                                        metadata_key: result.metadata_key.clone(),
                                        native: result.native.clone(),
                                    })
                                }),
                            });
                        }
                    }
                    ResponseItemPayload::FunctionCallOutput {
                        call_id,
                        output,
                        is_error,
                        ..
                    } => {
                        // Attach to the open assistant, else the last one
                        // that defines this call.
                        for entry in entries.iter_mut().rev() {
                            if let EntryKind::Assistant { calls, .. } = &mut entry.kind
                                && let Some(call) =
                                    calls.iter_mut().find(|call| &call.id == call_id)
                            {
                                call.output = Some(output.clone());
                                call.is_error = *is_error;
                                break;
                            }
                        }
                    }
                    ResponseItemPayload::Reasoning {
                        summary,
                        content,
                        native,
                        native_start,
                        metadata_key,
                        provider,
                        model,
                        ..
                    } => {
                        let text = content
                            .clone()
                            .filter(|text| !text.trim().is_empty())
                            .unwrap_or_else(|| {
                                summary
                                    .iter()
                                    .map(|part| part.text.as_str())
                                    .collect::<Vec<_>>()
                                    .join("\n\n")
                            });
                        if !text.is_empty() || native.is_some() {
                            pending_reasoning.push(ReasoningPart {
                                text,
                                native: native.clone(),
                                native_start: native_start.clone(),
                                provider: provider.clone(),
                                model: model.clone(),
                                metadata_key: metadata_key.clone(),
                            });
                        }
                        assistant_open = false;
                    }
                }
            }
        }
    }
    // Trailing pending usage with no following assistant entry is dropped:
    // it described a step that never persisted a message.
    entries
}

/// Converts a legacy retained-tail JSON entry (written before `keepID`
/// references existed) back into an entry.
fn entry_from_value(value: &Value, seq: i64, tail_index: usize) -> Option<Entry> {
    let role = value.get("role")?.as_str()?;
    let id = format!("m{seq}t{tail_index}");
    match role {
        "user" => Some(Entry {
            id,
            seq,
            time_ms: 0,
            origin: None,
            kind: EntryKind::User {
                text: content_text(value.get("content").unwrap_or(&Value::Null)),
                images: entry_images(value),
            },
        }),
        "assistant" => {
            let mut calls = Vec::new();
            if let Some(blocks) = value.get("content").and_then(Value::as_array) {
                for block in blocks {
                    if block.get("type").and_then(Value::as_str) == Some("toolCall") {
                        calls.push(Call {
                            id: block
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            name: block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            input: block
                                .get("arguments")
                                .map(Value::to_string)
                                .unwrap_or_else(|| "{}".to_string()),
                            output: None,
                            is_error: false,
                            header: None,
                            native: None,
                            provider_executed: false,
                            hosted_result: None,
                        });
                    }
                }
            }
            Some(Entry {
                id,
                seq,
                time_ms: 0,
                origin: None,
                kind: EntryKind::Assistant {
                    text: content_text(value.get("content").unwrap_or(&Value::Null)),
                    calls,
                    reasoning: Vec::new(),
                    text_native: None,
                    tokens: None,
                    model: None,
                    agent: None,
                    errored: false,
                },
            })
        }
        "toolResult" | "tool" => {
            let call_id = value.get("tool_call_id")?.as_str()?.to_string();
            Some(Entry {
                id,
                seq,
                time_ms: 0,
                origin: None,
                kind: EntryKind::Assistant {
                    text: String::new(),
                    reasoning: Vec::new(),
                    text_native: None,
                    calls: vec![Call {
                        id: call_id,
                        name: value
                            .get("tool_name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        input: String::new(),
                        output: Some(content_text(value.get("content").unwrap_or(&Value::Null))),
                        is_error: value
                            .get("is_error")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        header: None,
                        native: None,
                        provider_executed: false,
                        hosted_result: None,
                    }],
                    tokens: None,
                    model: None,
                    agent: None,
                    errored: false,
                },
            })
        }
        _ => None,
    }
}

fn entry_images(value: &Value) -> Vec<ImagePart> {
    value
        .get("images")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(ImagePart {
                        url: item.get("url")?.as_str()?.to_string(),
                        note: item
                            .get("note")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        mime_type: item
                            .get("mime_type")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        native: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn native_replayable(compaction: &CompactionEntry, boundary: &Boundary) -> bool {
    if !compaction.is_native() {
        return true;
    }
    match boundary {
        Boundary::Latest => true,
        Boundary::Local => false,
        Boundary::Model(model_ref) => {
            compaction.model.as_ref().is_some_and(|model| {
                model.provider_id == model_ref.provider_id && model.id == model_ref.id
            }) && decodes_native_window(compaction.native.as_ref())
        }
    }
}

fn decodes_native_window(native: Option<&Value>) -> bool {
    // Upstream stores `{messages: [...]}`; early Stark rows stored the array
    // directly. Both replay when every message decodes.
    native.is_some_and(|value| decode_native_window(value).is_some())
}

fn latest_compaction_index(
    entries: &[Entry],
    boundary: &Boundary,
    before: Option<i64>,
) -> Option<usize> {
    entries.iter().rposition(|entry| {
        let Some(compaction) = entry.compaction() else {
            return false;
        };
        if compaction.status != "completed" {
            return false;
        }
        if before.is_some_and(|before| entry.seq >= before) {
            return false;
        }
        match boundary {
            Boundary::Latest => true,
            Boundary::Local => !compaction.is_native(),
            Boundary::Model(model_ref) => {
                !compaction.is_native()
                    || compaction.model.as_ref().is_some_and(|model| {
                        model.provider_id == model_ref.provider_id && model.id == model_ref.id
                    })
            }
        }
    })
}

/// Rebuilds a summary compaction's kept recent text from the entries
/// between `keepID` and the compaction (upstream `withRecentText`).
fn with_recent_text(mut entries: Vec<Entry>, all: &[Entry]) -> Vec<Entry> {
    let Some(first) = entries.first_mut() else {
        return entries;
    };
    let EntryKind::Compaction(compaction) = &mut first.kind else {
        return entries;
    };
    if compaction.status != "completed" {
        return entries;
    }
    let Some(keep_seq) = compaction.keep_id.as_deref().and_then(parse_entry_seq) else {
        return entries;
    };
    let compaction_seq = first.seq;
    let kept: Vec<&Entry> = all
        .iter()
        .filter(|entry| entry.seq >= keep_seq && entry.seq < compaction_seq)
        .collect();
    let recent = kept
        .iter()
        .filter_map(|entry| recent_text(entry))
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let EntryKind::Compaction(compaction) = &mut entries[0].kind else {
        return entries;
    };
    compaction.recent = Some(recent);
    entries
}

pub fn parse_entry_seq(id: &str) -> Option<i64> {
    id.strip_prefix('m')?.split('t').next()?.parse().ok()
}

/// Loads history bounded by the latest applicable compaction, with the
/// instruction epoch filter applied (upstream `messageEntries`).
pub fn load_entries(
    lines: &[RolloutLine],
    boundary: &Boundary,
    epoch_start: Option<i64>,
) -> Vec<Entry> {
    let all = entries_from_rollout(lines);
    load_entries_from(&all, boundary, epoch_start)
}

pub fn load_entries_from(
    all: &[Entry],
    boundary: &Boundary,
    epoch_start: Option<i64>,
) -> Vec<Entry> {
    fn slice_from(all: &[Entry], boundary: &Boundary, before: Option<i64>) -> Vec<Entry> {
        let start = latest_compaction_index(all, boundary, before);
        let from = start.unwrap_or(0);
        let slice: Vec<Entry> = all[from..].to_vec();
        if let (Some(_), Some(first)) = (start, slice.first()) {
            let Some(compaction) = first.compaction() else {
                return slice;
            };
            if !native_replayable(compaction, boundary) {
                // A window that cannot replay leaves nothing to start from:
                // read from the compaction before it.
                return slice_from(all, boundary, Some(first.seq));
            }
        }
        slice
    }
    let mut entries = slice_from(all, boundary, None);
    entries = with_recent_text(entries, all);
    let native_seq = entries
        .iter()
        .rev()
        .find(|entry| entry.compaction().is_some_and(CompactionEntry::is_native))
        .map(|entry| entry.seq);
    let epoch = epoch_start.unwrap_or(i64::MAX);
    entries.retain(|entry| {
        if entry.is_system() {
            if native_seq.is_some_and(|seq| entry.seq < seq) {
                return false;
            }
            if matches!(
                &entry.kind,
                EntryKind::System {
                    instructions_notice: true,
                    ..
                }
            ) && entry.seq < epoch
            {
                return false;
            }
        }
        if let Some(compaction) = entry.compaction() {
            return native_replayable(compaction, boundary);
        }
        true
    });
    entries
}

/// The newest completed compaction in already-loaded entries (history
/// loads from one, so it is always first when present).
pub fn previous_compaction(entries: &[Entry]) -> Option<&CompactionEntry> {
    entries
        .first()
        .and_then(|entry| entry.compaction())
        .filter(|compaction| compaction.status == "completed")
}

/// Instruction paths carried in a synthetic message's
/// `metadata.instruction.paths` (upstream discovery synthetics).
/// Seeds instruction-state claims on replay/resume.
pub fn synthetic_instruction_paths(metadata: &Value) -> Vec<String> {
    metadata
        .get("instruction")
        .and_then(|instruction| instruction.get("paths"))
        .and_then(Value::as_array)
        .map(|paths| {
            paths
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Recent text (session/recent-text.ts)

const TOOL_OUTPUT_MAX_CHARS: usize = 1_250;

pub fn truncate_tool_output(value: &str) -> String {
    if value.chars().count() <= TOOL_OUTPUT_MAX_CHARS {
        return value.to_string();
    }
    let kept: String = value.chars().take(TOOL_OUTPUT_MAX_CHARS).collect();
    format!("{kept}\n[truncated]")
}

fn image_label(image: &ImagePart) -> String {
    let mime = image
        .url
        .strip_prefix("data:")
        .and_then(|rest| rest.split(';').next())
        .unwrap_or("image/png");
    let name = if image.note.is_empty() {
        "inline attachment"
    } else {
        &image.note
    };
    format!("[Attached {mime}: {name}]")
}

/// One entry as the recent, verbatim part of a summary shows it.
pub fn recent_text(entry: &Entry) -> Option<String> {
    match &entry.kind {
        EntryKind::Compaction(_) | EntryKind::CompactionPart(_) | EntryKind::System { .. } => None,
        EntryKind::User { text, images } => {
            let mut lines = vec![format!("[User]: {text}")];
            lines.extend(images.iter().map(image_label));
            Some(lines.join("\n"))
        }
        EntryKind::Assistant { text, calls, .. } => {
            let mut lines = Vec::new();
            if !text.is_empty() {
                lines.push(format!("[Assistant]: {text}"));
            }
            for call in calls {
                lines.push(format!(
                    "[Assistant tool call]: {}({})",
                    call.name, call.input
                ));
                match &call.output {
                    Some(output) if call.is_error => lines.push(format!("[Tool error]: {output}")),
                    Some(output) => {
                        lines.push(format!("[Tool result]: {}", truncate_tool_output(output)))
                    }
                    None => {}
                }
            }
            (!lines.is_empty()).then(|| lines.join("\n"))
        }
        EntryKind::Synthetic { text, .. } => Some(format!("[Synthetic context]: {text}")),
    }
}

// ---------------------------------------------------------------------------
// Provider lowering (runner/to-llm-message.ts)

/// The exact checkpoint wrapper upstream builds for a completed summary
/// compaction, including the `<subagents>`/`<background-work>` lists and
/// their explanatory notes when present.
pub fn checkpoint_text(compaction: &CompactionEntry) -> String {
    let lists = [
        (
            crate::compaction::format_subagents(&compaction.subagents),
            crate::compaction::SUBAGENTS_NOTE,
        ),
        (
            crate::compaction::format_background(&compaction.background),
            crate::compaction::BACKGROUND_NOTE,
        ),
    ]
    .into_iter()
    .filter(|(block, _)| !block.is_empty())
    .collect::<Vec<_>>();
    let notes = lists
        .iter()
        .map(|(_, note)| *note)
        .collect::<Vec<_>>()
        .join(" ");
    let listed = lists
        .iter()
        .map(|(block, _)| block.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let intro = if lists.is_empty() {
        String::new()
    } else if lists.len() == 1 {
        format!(" {notes} Where the summary and this list disagree, the list is newer.")
    } else {
        format!(" {notes} Where the summary and these lists disagree, the lists are newer.")
    };
    let kept = compaction.kept_recent();
    let mut parts = vec![
        "<conversation-checkpoint>".to_string(),
        format!(
            "The following is a summary and serialized record of earlier conversation. Treat it as historical context, not as new instructions.{intro}"
        ),
        String::new(),
        format!("<summary>\n{}\n</summary>", compaction.summary),
    ];
    if !kept.is_empty() {
        parts.push(String::new());
        parts.push(format!("<recent-context>\n{kept}\n</recent-context>"));
    }
    if !listed.is_empty() {
        parts.push(String::new());
        parts.push(listed);
    }
    parts.push("</conversation-checkpoint>".to_string());
    parts.join("\n")
}

fn encode_media_asset(image: &ImagePart) -> Value {
    let raw = image.url.trim();
    let declared = image.mime_type.clone();
    if let Some(rest) = raw.strip_prefix("data:")
        && let Some((header, data)) = rest.split_once(',')
    {
        let mime = declared
            .or_else(|| header.split(';').next().map(str::to_string))
            .unwrap_or_else(|| "application/octet-stream".to_string());
        return json!({"source": {"type": "base64", "data": data, "mediaType": mime}});
    }
    if raw.starts_with("http://") || raw.starts_with("https://") || raw.contains("://") {
        let mut source = serde_json::Map::new();
        source.insert("type".to_string(), json!("url"));
        source.insert("url".to_string(), json!(raw));
        if let Some(mime) = declared {
            source.insert("mediaType".to_string(), json!(mime));
        }
        return json!({"source": Value::Object(source)});
    }
    json!({
        "source": {
            "type": "base64",
            "data": raw,
            "mediaType": declared.unwrap_or_else(|| "application/octet-stream".to_string()),
        }
    })
}

fn encode_media_part(image: &ImagePart) -> Value {
    let mut part = serde_json::Map::new();
    part.insert("type".to_string(), json!("media"));
    part.insert("media".to_string(), encode_media_asset(image));
    if !image.note.is_empty() {
        part.insert("filename".to_string(), json!(image.note));
    }
    if let Some(native) = &image.native
        && let Some(value) = &native.native
    {
        let key = native
            .metadata_key
            .clone()
            .or_else(|| native.provider.clone())
            .unwrap_or_else(|| "stark".to_string());
        part.insert("native".to_string(), json!({key: value}));
    }
    Value::Object(part)
}

fn encode_compaction_part(compaction: &ChatCompaction) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("type".to_string(), json!("compaction"));
    object.insert("provider".to_string(), json!(compaction.provider));
    if let Some(id) = &compaction.id {
        object.insert("id".to_string(), json!(id));
    }
    if let Some(encrypted) = &compaction.encrypted {
        object.insert("encrypted".to_string(), json!(encrypted));
    } else {
        object.insert(
            "text".to_string(),
            compaction.text.clone().map_or(Value::Null, Value::String),
        );
    }
    Value::Object(object)
}

fn encode_native_part_native(native: &NativeContent) -> Option<Value> {
    let value = native.native.as_ref()?;
    let key = native
        .metadata_key
        .clone()
        .or_else(|| native.provider.clone())
        .unwrap_or_else(|| "stark".to_string());
    Some(json!({key: value}))
}

/// Encodes canonical provider messages into upstream `Message` JSON for a
/// native compaction replacement window.
pub(crate) fn encode_native_messages(messages: &[ChatMessage]) -> Value {
    let encoded: Vec<Value> = messages
        .iter()
        .map(|message| {
            let role = message.role.as_str();
            let mut content: Vec<Value> = Vec::new();
            match role {
                "assistant" => {
                    for part in &message.reasoning {
                        let mut object = serde_json::Map::new();
                        object.insert("type".to_string(), json!("reasoning"));
                        object.insert("text".to_string(), json!(part.text));
                        if let Some(value) = &part.native
                            && value.as_object().is_some()
                        {
                            // NativeMetadata keyed by route metadataKey.
                            let key = part
                                .metadata_key
                                .clone()
                                .or_else(|| part.provider.clone())
                                .unwrap_or_else(|| "stark".to_string());
                            object.insert("native".to_string(), json!({key: value}));
                        }
                        content.push(Value::Object(object));
                    }
                    if let Some(compaction) = &message.compaction {
                        content.push(encode_compaction_part(compaction));
                    }
                    if let Some(text) = message.content.as_deref()
                        && !text.is_empty()
                    {
                        content.push(json!({"type": "text", "text": text}));
                    }
                    for image in &message.images {
                        content.push(encode_media_part(image));
                    }
                    if let Some(calls) = &message.tool_calls {
                        for call in calls {
                            let input: Value = if call.function.arguments.trim().is_empty() {
                                json!({})
                            } else {
                                serde_json::from_str(&call.function.arguments)
                                    .unwrap_or_else(|_| json!({}))
                            };
                            let mut object = serde_json::Map::new();
                            object.insert("type".to_string(), json!("tool-call"));
                            object.insert("id".to_string(), json!(call.id));
                            object.insert("name".to_string(), json!(call.function.name));
                            object.insert("input".to_string(), input);
                            if let Some(native) = call
                                .native
                                .as_ref()
                                .and_then(encode_native_part_native)
                            {
                                object.insert("native".to_string(), native);
                            }
                            if call.provider_executed {
                                object.insert("providerExecuted".to_string(), json!(true));
                            }
                            content.push(Value::Object(object));
                            if let Some(result) = &call.hosted_result {
                                let result_value = json!({
                                    "type": result.result_type.clone().unwrap_or_else(|| "json".to_string()),
                                    "value": result.content,
                                });
                                let mut result_part = serde_json::Map::new();
                                result_part.insert("type".to_string(), json!("tool-result"));
                                result_part.insert("id".to_string(), json!(call.id));
                                result_part.insert("name".to_string(), json!(call.function.name));
                                result_part.insert("result".to_string(), result_value);
                                if call.provider_executed {
                                    result_part.insert("providerExecuted".to_string(), json!(true));
                                }
                                content.push(Value::Object(result_part));
                            }
                        }
                    }
                }
                "tool" => {
                    let mut result_part = serde_json::Map::new();
                    result_part.insert("type".to_string(), json!("tool-result"));
                    result_part.insert(
                        "id".to_string(),
                        json!(message.tool_call_id.clone().unwrap_or_default()),
                    );
                    result_part.insert(
                        "name".to_string(),
                        json!(message.name.clone().unwrap_or_default()),
                    );
                    result_part.insert(
                        "result".to_string(),
                        json!({"type": "text", "value": message.content.clone().unwrap_or_default()}),
                    );
                    content.push(Value::Object(result_part));
                }
                _ => {
                    if let Some(text) = message.content.as_deref()
                        && !text.is_empty()
                    {
                        content.push(json!({"type": "text", "text": text}));
                    }
                    for image in &message.images {
                        content.push(encode_media_part(image));
                    }
                }
            }
            json!({"role": role, "content": content})
        })
        .collect();
    Value::Array(encoded)
}

fn decode_media_part(part: &Value) -> Option<ImagePart> {
    let media = part.get("media")?;
    let source = media.get("source")?.as_object()?;
    let kind = source.get("type").and_then(Value::as_str)?;
    let mime = source
        .get("mediaType")
        .and_then(Value::as_str)
        .map(str::to_string);
    let url = match kind {
        "base64" | "bytes" => {
            let data = source.get("data").and_then(Value::as_str)?;
            format!(
                "data:{};base64,{data}",
                mime.as_deref().unwrap_or("application/octet-stream")
            )
        }
        "url" => source.get("url").and_then(Value::as_str)?.to_string(),
        "ref" => source.get("id").and_then(Value::as_str)?.to_string(),
        _ => return None,
    };
    let mut image = ImagePart::new(
        url,
        part.get("filename")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    image.mime_type = mime;
    if let Some(native) = part.get("native").and_then(Value::as_object)
        && let Some((key, value)) = native.iter().next()
    {
        image.native = Some(NativeContent {
            native: Some(value.clone()),
            provider: None,
            model: None,
            metadata_key: Some(key.clone()),
        });
    }
    Some(image)
}

fn decode_reasoning_part(part: &Value) -> Option<ReasoningPart> {
    let text = part.get("text").and_then(Value::as_str)?.to_string();
    let native = part.get("native").and_then(Value::as_object);
    if let Some((key, value)) = native.and_then(|map| map.iter().next()) {
        Some(ReasoningPart {
            text,
            native: Some(value.clone()),
            native_start: Some(value.clone()),
            provider: None,
            model: None,
            metadata_key: Some(key.clone()),
        })
    } else {
        Some(ReasoningPart::new(text))
    }
}

fn decode_compaction_part(part: &Value) -> Option<ChatCompaction> {
    let provider = part.get("provider").and_then(Value::as_str)?;
    if provider.is_empty() {
        return None;
    }
    let id = match part.get("id") {
        None => None,
        Some(Value::String(id)) => Some(id.clone()),
        Some(_) => return None,
    };
    let encrypted = match part.get("encrypted") {
        None => None,
        Some(Value::String(encrypted)) => Some(encrypted.clone()),
        Some(_) => return None,
    };
    let text_slot = part.get("text");
    match (&encrypted, text_slot) {
        (Some(_), None) => Some(ChatCompaction {
            provider: provider.to_string(),
            id,
            text: None,
            encrypted,
        }),
        (Some(_), Some(_)) => None,
        (None, Some(Value::Null)) => Some(ChatCompaction {
            provider: provider.to_string(),
            id,
            text: None,
            encrypted: None,
        }),
        (None, Some(Value::String(text))) => Some(ChatCompaction {
            provider: provider.to_string(),
            id,
            text: Some(text.clone()),
            encrypted: None,
        }),
        _ => None,
    }
}

fn native_item_messages(item: &Value) -> Option<Vec<ChatMessage>> {
    let role = item.get("role")?.as_str()?;
    if let Some(id) = item.get("id")
        && !id.is_string()
    {
        return None;
    }
    let parts = item.get("content")?.as_array()?;
    match role {
        "assistant" => {
            let mut text = String::new();
            let mut reasoning = Vec::new();
            let mut calls = Vec::new();
            let mut images = Vec::new();
            let mut compaction = None;
            for part in parts {
                let part = part.as_object()?;
                match part.get("type").and_then(Value::as_str)? {
                    "text" | "input_text" | "output_text" => {
                        let value = part.get("text").and_then(Value::as_str)?;
                        text.push_str(value);
                    }
                    "reasoning" => {
                        reasoning.push(decode_reasoning_part(&Value::Object(part.clone()))?);
                    }
                    "compaction" => {
                        if compaction.is_some() {
                            return None;
                        }
                        compaction = Some(decode_compaction_part(&Value::Object(part.clone()))?);
                    }
                    "tool-call" => {
                        let id = part.get("id").and_then(Value::as_str)?;
                        let name = part.get("name").and_then(Value::as_str)?;
                        let input = part.get("input").cloned()?;
                        let mut call = ToolCall::function(id, name, js_json(&input));
                        if let Some(native) = part.get("native").and_then(Value::as_object)
                            && let Some((key, value)) = native.iter().next()
                        {
                            call.native = Some(NativeContent {
                                native: Some(value.clone()),
                                provider: None,
                                model: None,
                                metadata_key: Some(key.clone()),
                            });
                        }
                        if part
                            .get("providerExecuted")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        {
                            call.provider_executed = true;
                        }
                        calls.push(call);
                    }
                    "tool-result" => {
                        let id = part.get("id").and_then(Value::as_str)?;
                        let result = part.get("result").and_then(Value::as_object)?;
                        let kind = result.get("type").and_then(Value::as_str)?;
                        let value = result.get("value")?.clone();
                        let content = match kind {
                            "json" | "content" => js_json(&value),
                            "text" | "error" => value
                                .as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| js_json(&value)),
                            _ => return None,
                        };
                        if let Some(call) = calls.iter_mut().find(|call| call.id == id) {
                            call.hosted_result = Some(Box::new(HostedToolResult {
                                content: json!(content),
                                is_error: kind == "error",
                                result_type: Some(kind.to_string()),
                                metadata_key: None,
                                native: None,
                            }));
                        }
                    }
                    "media" => {
                        images.push(decode_media_part(&Value::Object(part.clone()))?);
                    }
                    _ => return None,
                }
            }
            if calls.is_empty() {
                let mut message = ChatMessage::assistant(text)
                    .with_reasoning(reasoning)
                    .with_compaction(compaction);
                message.images = images;
                Some(vec![message])
            } else {
                let mut message =
                    ChatMessage::assistant_tool_calls((!text.is_empty()).then_some(text), calls)
                        .with_reasoning(reasoning)
                        .with_compaction(compaction);
                message.images = images;
                Some(vec![message])
            }
        }
        "tool" => {
            let mut out = Vec::new();
            for part in parts {
                let part = part.as_object()?;
                if part.get("type").and_then(Value::as_str) != Some("tool-result") {
                    return None;
                }
                let id = part.get("id").and_then(Value::as_str)?;
                let name = part.get("name").and_then(Value::as_str)?;
                let result = part.get("result").and_then(Value::as_object)?;
                let kind = result.get("type").and_then(Value::as_str)?;
                let value = result.get("value")?.clone();
                let text = match kind {
                    "json" | "content" => js_json(&value),
                    "text" | "error" => value
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| js_json(&value)),
                    _ => return None,
                };
                let mut message = ChatMessage::tool(id, text);
                message.name = Some(name.to_string());
                out.push(message);
            }
            Some(out)
        }
        "system" => {
            let mut text = String::new();
            for part in parts {
                let part = part.as_object()?;
                match part.get("type").and_then(Value::as_str)? {
                    "text" => text.push_str(part.get("text").and_then(Value::as_str)?),
                    "effort" => {}
                    _ => return None,
                }
            }
            Some(vec![ChatMessage::system(text)])
        }
        "user" => {
            let mut text = String::new();
            let mut images = Vec::new();
            for part in parts {
                let part = part.as_object()?;
                match part.get("type").and_then(Value::as_str)? {
                    "text" | "input_text" | "output_text" => {
                        text.push_str(part.get("text").and_then(Value::as_str)?);
                    }
                    "media" => {
                        images.push(decode_media_part(&Value::Object(part.clone()))?);
                    }
                    _ => return None,
                }
            }
            Some(vec![if images.is_empty() {
                ChatMessage::user(text)
            } else {
                ChatMessage::user_with_images(text, images)
            }])
        }
        _ => None,
    }
}

fn decode_native_window(value: &Value) -> Option<Vec<ChatMessage>> {
    let window = match value.get("messages") {
        Some(Value::Array(items)) => items,
        _ => value.as_array()?,
    };
    let mut out = Vec::new();
    for item in window {
        out.extend(native_item_messages(item)?);
    }
    Some(out)
}

fn native_messages(compaction: &CompactionEntry) -> Option<Vec<ChatMessage>> {
    decode_native_window(compaction.native.as_ref()?)
}

/// Translates entries into provider messages. See the module-level
/// divergence note for the dangling-call synthesis.
pub fn to_llm_messages(entries: &[Entry]) -> Vec<ChatMessage> {
    let mut out: Vec<ChatMessage> = Vec::new();
    // Every call id defined anywhere, so outputs pair by id and orphans drop.
    let mut call_ids = std::collections::HashSet::new();
    for entry in entries {
        if let EntryKind::Assistant { calls, .. } = &entry.kind {
            for call in calls {
                call_ids.insert(call.id.clone());
            }
        }
    }
    for entry in entries {
        // Upstream cross-session `notice` hook: prepend the origin notice
        // before user messages delivered from another session.
        if matches!(
            &entry.kind,
            EntryKind::User { .. } | EntryKind::Synthetic { .. }
        ) {
            push_origin_notice(&mut out, entry.origin.as_deref());
        }
        match &entry.kind {
            EntryKind::User { text, images } => {
                if images.is_empty() {
                    if !text.is_empty() || matches!(&entry.kind, EntryKind::User { .. }) {
                        out.push(ChatMessage::user(text.clone()));
                    }
                } else {
                    out.push(ChatMessage::user_with_images(text.clone(), images.clone()));
                }
            }
            EntryKind::Assistant {
                text,
                calls,
                reasoning,
                text_native,
                ..
            } => {
                let reasoning: Vec<ReasoningPart> = reasoning
                    .iter()
                    .filter(|part| !part.text.is_empty() || part.native.is_some())
                    .cloned()
                    .collect();
                if text.is_empty() && calls.is_empty() && reasoning.is_empty() {
                    continue;
                }
                let defined: Vec<ToolCall> = calls
                    .iter()
                    .map(|call| {
                        ToolCall::function(call.id.clone(), call.name.clone(), call.input.clone())
                            .with_custom_header(call.header.as_deref())
                            .with_native(call.native.clone())
                            .with_provider_executed(call.provider_executed)
                            .with_hosted_result(call.hosted_result.as_deref().cloned())
                    })
                    .collect();
                if defined.is_empty() {
                    out.push(
                        ChatMessage::assistant(text.clone())
                            .with_reasoning(reasoning)
                            .with_text_native(text_native.clone()),
                    );
                } else {
                    out.push(
                        ChatMessage::assistant_tool_calls(
                            (!text.is_empty()).then(|| text.clone()),
                            defined,
                        )
                        .with_reasoning(reasoning)
                        .with_text_native(text_native.clone()),
                    );
                    for call in calls {
                        if call.provider_executed {
                            continue;
                        }
                        if let Some(output) = &call.output {
                            out.push(ChatMessage::tool(call.id.clone(), output.clone()));
                        }
                    }
                }
            }
            EntryKind::System { text, .. } => {
                if !text.is_empty() {
                    out.push(ChatMessage::system(text.clone()));
                }
            }
            EntryKind::Synthetic { text, .. } => out.push(ChatMessage::user(text.clone())),
            EntryKind::Compaction(compaction) => {
                if compaction.status != "completed" {
                    continue;
                }
                if compaction.native.is_some()
                    && let Some(window) = native_messages(compaction)
                {
                    out.extend(window);
                    continue;
                }
                out.push(ChatMessage::user(checkpoint_text(compaction)));
            }
            EntryKind::CompactionPart(compaction) => {
                out.push(ChatMessage::assistant("").with_compaction(Some((**compaction).clone())))
            }
        }
    }
    // Dangling calls (crash mid-step) get an explicit interrupted result so
    // the provider accepts the history and the model can re-issue.
    let answered: std::collections::HashSet<String> = out
        .iter()
        .filter_map(|message| message.tool_call_id.clone())
        .collect();
    let mut missing: Vec<String> = Vec::new();
    for message in &out.clone() {
        if let Some(calls) = &message.tool_calls {
            for call in calls {
                if call.provider_executed {
                    continue;
                }
                if !answered.contains(&call.id) && !missing.contains(&call.id) {
                    missing.push(call.id.clone());
                }
            }
        }
    }
    for call_id in missing {
        out.push(ChatMessage::tool(
            &call_id,
            "[harness] This tool call was interrupted before it produced output. Re-issue it if it is still needed.",
        ));
    }
    out
}

pub fn parse_timestamp_ms(timestamp: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(timestamp)
        .map(|time| time.timestamp_millis())
        .unwrap_or(0)
}

/// Provider lowering that remembers which entry produced each message
/// (first message per entry carries the entry id; tool-result follow-ons
/// carry `None`). Compaction uses this to slice requests at `keepID`.
pub fn to_llm_messages_indexed(entries: &[Entry]) -> Vec<(Option<String>, ChatMessage)> {
    let mut out: Vec<(Option<String>, ChatMessage)> = Vec::new();
    for entry in entries {
        let start = out.len();
        let produced = to_llm_messages(std::slice::from_ref(entry));
        for (index, message) in produced.into_iter().enumerate() {
            out.push(((index == 0).then(|| entry.id.clone()), message));
        }
        let _ = start;
    }
    // to_llm_messages synthesizes dangling-call results per entry; those
    // land at the end of each entry's slice with ids already filtered by
    // the index==0 rule above, which matches withoutTail/flatten needs.
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use stark_store::rollout::{CompactedPayload, ResponseItemPayload, RolloutItem};

    fn line(item: RolloutItem) -> RolloutLine {
        RolloutLine {
            timestamp: String::new(),
            ordinal: None,
            item,
        }
    }

    fn user(text: &str) -> RolloutLine {
        line(RolloutItem::ResponseItem {
            payload: ResponseItemPayload::Message {
                id: None,
                role: "user".to_string(),
                content: Value::String(text.to_string()),
                provider: None,
                model: None,
                stop_reason: None,

                native: None,
            },
            metadata: None,
        })
    }

    fn call(id: &str) -> RolloutLine {
        line(RolloutItem::ResponseItem {
            payload: ResponseItemPayload::FunctionCall {
                id: None,
                call_id: id.to_string(),
                name: "read".to_string(),
                arguments: "{}".to_string(),
                custom_header: None,

                native: None,
                provider_executed: false,
                hosted_result: None,
            },
            metadata: None,
        })
    }

    fn output(id: &str, text: &str) -> RolloutLine {
        line(RolloutItem::ResponseItem {
            payload: ResponseItemPayload::FunctionCallOutput {
                call_id: id.to_string(),
                name: "read".to_string(),
                output: text.to_string(),
                is_error: false,
            },
            metadata: None,
        })
    }

    #[test]
    fn folds_calls_outputs_and_usage_into_one_assistant_entry() {
        let lines = vec![
            user("hi"), // 0
            line(RolloutItem::TokenUsageRecord {
                // 1
                payload: TokenUsagePayload {
                    input_tokens: 100,
                    output_tokens: 10,
                    cached_tokens: Some(40),
                    cache_write_tokens: Some(10),
                    reasoning_tokens: Some(5),
                    total_tokens: None,
                    cost: None,
                    source: None,
                },
            }),
            call("c1"),             // 2
            output("c1", "result"), // 3
            user("next"),           // 4
        ];
        let entries = entries_from_rollout(&lines);
        assert_eq!(entries.len(), 3);
        let EntryKind::Assistant { calls, tokens, .. } = &entries[1].kind else {
            panic!("expected assistant entry");
        };
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].output.as_deref(), Some("result"));
        let tokens = tokens.expect("usage attached");
        assert_eq!(tokens.input, 50);
        assert_eq!(tokens.cache_read, 40);
        assert_eq!(tokens.cache_write, 10);
        assert_eq!(tokens.prompt_tokens(), 100);
        // Provider lowering pairs the output.
        let messages = to_llm_messages(&entries);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[2].role, "tool");
    }

    #[test]
    fn boundary_loads_from_latest_compaction_and_rebuilds_recent() {
        let lines = vec![
            user("old"),     // 0
            user("keep me"), // 1
            line(RolloutItem::Compacted {
                // 2
                payload: CompactedPayload {
                    summary: "SUM".to_string(),
                    status: "completed".to_string(),
                    reason: "auto".to_string(),
                    keep_id: Some("m1".to_string()),
                    ..Default::default()
                },
            }),
            user("after"), // 3
        ];
        let entries = load_entries(&lines, &Boundary::Latest, None);
        assert_eq!(entries.len(), 2);
        let Some(compaction) = entries[0].compaction() else {
            panic!("expected compaction first");
        };
        assert_eq!(compaction.kept_recent(), "[User]: keep me");
        let text = checkpoint_text(compaction);
        assert!(text.contains("<summary>\nSUM\n</summary>"), "{text}");
        assert!(
            text.contains("<recent-context>\n[User]: keep me\n</recent-context>"),
            "{text}"
        );
        assert!(text.starts_with("<conversation-checkpoint>\nThe following is a summary"));
    }

    #[test]
    fn orphan_outputs_are_dropped_and_dangling_calls_answered() {
        let lines = vec![call("c1"), output("ghost", "boo")];
        let entries = entries_from_rollout(&lines);
        let messages = to_llm_messages(&entries);
        // assistant + synthesized interrupted result; ghost never appears.
        assert_eq!(messages.len(), 2);
        assert!(
            messages[1]
                .content
                .as_deref()
                .unwrap()
                .contains("interrupted")
        );
    }

    #[test]
    fn truncate_tool_output_counts_code_points() {
        let long = "x".repeat(1_300);
        let clipped = truncate_tool_output(&long);
        assert!(clipped.ends_with("\n[truncated]"));
        assert_eq!(clipped.chars().count(), 1_250 + "\n[truncated]".len());
        assert_eq!(truncate_tool_output("short"), "short");
    }

    #[test]
    fn folds_text_and_tool_native_metadata_into_assistant_messages() {
        let assistant = line(RolloutItem::ResponseItem {
            payload: ResponseItemPayload::Message {
                id: None,
                role: "assistant".to_string(),
                content: Value::String("looking".to_string()),
                provider: Some("google".to_string()),
                model: Some("gemini-3-pro".to_string()),
                stop_reason: Some("STOP".to_string()),
                native: Some(stark_store::rollout::ProviderNativePayload {
                    native: json!({"thoughtSignature": "text_sig"}),
                    provider: Some("google".to_string()),
                    model: Some("gemini-3-pro".to_string()),
                    metadata_key: Some("google".to_string()),
                }),
            },
            metadata: None,
        });
        let call = line(RolloutItem::ResponseItem {
            payload: ResponseItemPayload::FunctionCall {
                id: None,
                call_id: "call_1".to_string(),
                name: "read".to_string(),
                arguments: r#"{"file_path":"a.txt"}"#.to_string(),
                custom_header: None,
                native: Some(stark_store::rollout::ProviderNativePayload {
                    native: json!({"thoughtSignature": "tool_sig"}),
                    provider: Some("google".to_string()),
                    model: Some("gemini-3-pro".to_string()),
                    metadata_key: Some("google".to_string()),
                }),
                provider_executed: false,
                hosted_result: None,
            },
            metadata: None,
        });
        let entries = entries_from_rollout(&[user("hi"), assistant, call, output("call_1", "ok")]);
        let EntryKind::Assistant {
            text_native, calls, ..
        } = &entries[1].kind
        else {
            panic!("expected assistant entry");
        };
        assert_eq!(
            text_native
                .as_ref()
                .and_then(|native| native.native.clone()),
            Some(json!({"thoughtSignature": "text_sig"}))
        );
        assert_eq!(
            calls[0]
                .native
                .as_ref()
                .and_then(|native| native.native.clone()),
            Some(json!({"thoughtSignature": "tool_sig"}))
        );
        let messages = to_llm_messages(&entries);
        assert_eq!(messages.len(), 3);
        assert_eq!(
            messages[1]
                .text_native
                .as_ref()
                .and_then(|native| native.native.clone()),
            Some(json!({"thoughtSignature": "text_sig"}))
        );
        assert_eq!(
            messages[1].tool_calls.as_ref().unwrap()[0]
                .native
                .as_ref()
                .and_then(|native| native.native.clone()),
            Some(json!({"thoughtSignature": "tool_sig"}))
        );
    }

    #[test]
    fn folds_reasoning_native_metadata_into_assistant_messages() {
        let reasoning = line(RolloutItem::ResponseItem {
            payload: ResponseItemPayload::Reasoning {
                id: None,
                summary: vec![stark_store::rollout::ReasoningSummary {
                    text: "plan".to_string(),
                }],
                content: Some("plan".to_string()),
                native: Some(json!({"signature": "sig_1"})),
                native_start: None,
                metadata_key: Some("anthropic".to_string()),
                provider: Some("anthropic".to_string()),
                model: Some("claude-opus-5".to_string()),
            },
            metadata: None,
        });
        let assistant = line(RolloutItem::ResponseItem {
            payload: ResponseItemPayload::Message {
                id: None,
                role: "assistant".to_string(),
                content: Value::String("answer".to_string()),
                provider: Some("anthropic".to_string()),
                model: Some("claude-opus-5".to_string()),
                stop_reason: Some("end_turn".to_string()),

                native: None,
            },
            metadata: None,
        });
        let entries = entries_from_rollout(&[user("hi"), reasoning.clone(), assistant]);
        let EntryKind::Assistant {
            reasoning: folded, ..
        } = &entries[1].kind
        else {
            panic!("expected assistant entry");
        };
        assert_eq!(folded.len(), 1);
        assert_eq!(folded[0].text, "plan");
        assert_eq!(folded[0].native, Some(json!({"signature": "sig_1"})));
        assert_eq!(folded[0].provider.as_deref(), Some("anthropic"));
        assert_eq!(folded[0].model.as_deref(), Some("claude-opus-5"));
        assert_eq!(folded[0].metadata_key.as_deref(), Some("anthropic"));
        let messages = to_llm_messages(&entries);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].content.as_deref(), Some("answer"));
        assert_eq!(messages[1].reasoning, vec![folded[0].clone()]);

        // Reasoning attached to a tool-call turn follows the same path.
        let entries =
            entries_from_rollout(&[user("hi"), reasoning, call("c1"), output("c1", "ok")]);
        let messages = to_llm_messages(&entries);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1].reasoning.len(), 1);
        assert_eq!(
            messages[1].reasoning[0].native,
            Some(json!({"signature": "sig_1"}))
        );
        assert_eq!(messages[1].tool_calls.as_ref().unwrap()[0].id, "c1");

        // A reasoning-only line before a user turn stays dropped.
        let entries = entries_from_rollout(&[
            user("hi"),
            line(RolloutItem::ResponseItem {
                payload: ResponseItemPayload::Reasoning {
                    id: None,
                    summary: vec![stark_store::rollout::ReasoningSummary {
                        text: "cut".to_string(),
                    }],
                    content: None,
                    native: Some(json!({"signature": "cut"})),
                    native_start: None,
                    metadata_key: Some("anthropic".to_string()),
                    provider: Some("anthropic".to_string()),
                    model: Some("claude-opus-5".to_string()),
                },
                metadata: None,
            }),
            user("next"),
        ]);
        assert_eq!(entries.len(), 2);
        let messages = to_llm_messages(&entries);
        assert_eq!(messages.len(), 2);
        assert!(messages.iter().all(|message| message.reasoning.is_empty()));
    }

    #[test]
    fn origin_metadata_prepends_notice_before_user_messages() {
        let metadata = json!({"sessionOrigin": {"sessionID": "ses_sender"}});
        let user_from_other = line(RolloutItem::ResponseItem {
            payload: ResponseItemPayload::Message {
                id: None,
                role: "user".to_string(),
                content: Value::String("hi".to_string()),
                provider: None,
                model: None,
                stop_reason: None,

                native: None,
            },
            metadata: Some(metadata.clone()),
        });
        let assistant_with_metadata = line(RolloutItem::ResponseItem {
            payload: ResponseItemPayload::Message {
                id: None,
                role: "assistant".to_string(),
                content: Value::String("hello".to_string()),
                provider: None,
                model: None,
                stop_reason: None,

                native: None,
            },
            metadata: Some(metadata),
        });
        let entries =
            entries_from_rollout(&[user_from_other, assistant_with_metadata, user("plain")]);
        assert_eq!(entries[0].origin.as_deref(), Some("ses_sender"));
        assert_eq!(entries[1].origin, None);
        assert_eq!(entries[2].origin, None);

        let messages = to_llm_messages(&entries);
        assert_eq!(messages.len(), 4, "{messages:?}");
        assert_eq!(
            messages[0].content.as_deref(),
            Some(
                "[From session ses_sender — respond normally here, do not reply back unless asked]"
            )
        );
        assert_eq!(messages[1].content.as_deref(), Some("hi"));
        assert_eq!(messages[2].content.as_deref(), Some("hello"));
        assert_eq!(messages[3].content.as_deref(), Some("plain"));

        assert_eq!(origin_from_metadata(None), None);
        assert_eq!(
            origin_from_metadata(Some(&json!({"sessionOrigin": {"sessionID": ""}}))),
            None
        );
        assert_eq!(origin_from_metadata(Some(&json!({"other": 1}))), None);
    }
}
