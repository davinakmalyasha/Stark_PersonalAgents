//! OpenAI Responses protocol: request lowering and SSE stream parser.
//!
//! Ports upstream `vendor/opencode/packages/ai/src/protocols/open-responses.ts`
//! and the OpenAI-compatible surface in `openai-responses.ts` for Stark's
//! message/tool contract, including stateless (`store: false`) encrypted
//! reasoning replay (`include: ["reasoning.encrypted_content"]`), request-level
//! prompt-cache TTL options (`prompt_cache_options` / `prompt_cache_retention`),
//! session-affinity `prompt_cache_key` routing and upstream native provider
//! options (Open Responses generation options, reasoning mode/context,
//! allowed tools, context management and persistent-reasoning body shape),
//! provider-executed hosted tool items (web search, file search, code
//! interpreter, MCP, computer use, image generation and hosted clock helpers)
//! with native item replay/portable content fallback, upstream media lowering
//! (`input_image`, `input_file`, `input_audio`, `input_video` plus native
//! detail metadata), assistant message item ids and strict `phase` metadata
//! (`commentary` / `final_answer` / null) round-tripped through `text_native`,
//! and generated assistant media replay as portable image input. Namespaces
//! and async tools are not yet represented by Stark's `ChatMessage`.

use std::collections::{HashMap, HashSet};

use base64::Engine as _;
use serde_json::{Map, Value, json};

use crate::cache::CacheSetting;
use crate::{
    ChatCompaction, ChatMessage, CompactionCheckpointResponse, CompactionResponse, FreeformCustom,
    HostedToolResult, ImagePart, NativeContent, ProviderConfig, ProviderError, ProviderEvent,
    ProviderProtocol, ReasoningPart, ToolCall, Usage, js_json, normalize_reasoning_effort,
};

pub(crate) fn endpoint(config: &ProviderConfig) -> String {
    let base = config.base_url.trim_end_matches('/');
    if base.ends_with("/responses") {
        base.to_string()
    } else {
        format!("{base}/responses")
    }
}

pub(crate) fn accepts_sse_frame(_event_name: &str, data: &str) -> bool {
    !data.is_empty() && data != "null" && data != ": keepalive" && data != "[DONE]"
}

pub(crate) struct RequestBody<'a> {
    pub config: &'a ProviderConfig,
    pub messages: &'a [ChatMessage],
    /// Responses-shaped tool definitions from [`lower_tools`].
    pub tools: &'a [Value],
    pub customs: &'a HashMap<String, FreeformCustom>,
    pub temperature: f64,
    pub effort: Option<&'a str>,
    pub verbosity: Option<&'a str>,
    pub max_output_tokens: Option<u64>,
    /// Request-level cache policy (upstream `request.cache`).
    pub cache: CacheSetting,
    /// Session affinity used for the body-level `prompt_cache_key` routing hint.
    pub affinity: Option<&'a str>,
    /// Resolved upstream model `native` provider options.
    pub native: Option<&'a Value>,
}

/// Lower projected model-facing tools to OpenAI Responses tools. Calls the
/// same freeform capability check as OpenAI Chat, then flattens the custom
/// tool grammar into the Responses wire shape.
pub(crate) fn lower_tools(
    projected: &[Value],
    formats: &[String],
) -> (Vec<Value>, HashMap<String, FreeformCustom>) {
    let (converted, customs) = crate::freeform_tools(projected, formats);
    let tools = converted
        .iter()
        .filter_map(|tool| {
            if tool.get("type").and_then(Value::as_str) == Some("custom") {
                let custom = tool.get("custom")?;
                let format = custom.get("format").cloned().unwrap_or_else(|| json!({"type": "text"}));
                let format = if format.get("type").and_then(Value::as_str) == Some("grammar") {
                    let grammar = format.get("grammar")?;
                    json!({
                        "type": "grammar",
                        "syntax": grammar.get("syntax").cloned().unwrap_or_else(|| json!("lark")),
                        "definition": grammar.get("definition").cloned().unwrap_or_else(|| json!("")),
                    })
                } else {
                    json!({"type": "text"})
                };
                return Some(json!({
                    "type": "custom",
                    "name": custom.get("name").cloned().unwrap_or(Value::Null),
                    "description": custom
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                    "format": format,
                }));
            }
            let function = tool.get("function")?;
            let name = function.get("name").and_then(Value::as_str)?;
            let description = function
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let parameters = function
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
            Some(json!({
                "type": "function",
                "name": name,
                "description": description,
                "parameters": parameters,
                "strict": false,
            }))
        })
        .collect();
    (tools, customs)
}

fn valid_reasoning_item_id(metadata: &Map<String, Value>) -> Option<&str> {
    let id = metadata.get("itemId").and_then(Value::as_str)?;
    let separator = id.find('_')?;
    (separator > 0 && separator < id.len() - 1).then_some(id)
}

/// Lower one reasoning part to an Open Responses input item (upstream
/// `lowerReasoning`). Parts without same-route native state are skipped.
fn lower_reasoning(
    part: &crate::ReasoningPart,
    config: &ProviderConfig,
) -> Option<Map<String, Value>> {
    let metadata_key = crate::metadata_key(ProviderProtocol::OpenAiResponses, config);
    if !part.can_replay(config, &metadata_key) {
        return None;
    }
    let metadata = part.native.as_ref()?.as_object()?;
    let id = valid_reasoning_item_id(metadata);
    let encrypted = match metadata.get("reasoningEncryptedContent") {
        Some(Value::String(value)) => Some(Value::String(value.clone())),
        Some(Value::Null) => Some(Value::Null),
        _ => None,
    };
    let has_encrypted = matches!(encrypted, Some(Value::String(_)));
    if part.text.is_empty() && !has_encrypted {
        return None;
    }
    let mut item = Map::new();
    item.insert("type".to_string(), Value::String("reasoning".to_string()));
    if let Some(id) = id {
        item.insert("id".to_string(), Value::String(id.to_string()));
    }
    let summary = if part.text.is_empty() {
        Vec::new()
    } else {
        vec![json!({"type": "summary_text", "text": part.text})]
    };
    item.insert("summary".to_string(), Value::Array(summary));
    if let Some(encrypted) = encrypted {
        item.insert("encrypted_content".to_string(), encrypted);
    }
    Some(item)
}

fn invalid_request(message: impl Into<String>) -> ProviderError {
    ProviderError::HttpStatus {
        status: 400,
        body: message.into(),
        retry_after: None,
        retryable: None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MessagePhase {
    Commentary,
    FinalAnswer,
}

impl MessagePhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Commentary => "commentary",
            Self::FinalAnswer => "final_answer",
        }
    }

    fn parse(value: &Value) -> Option<Self> {
        match value.as_str()? {
            "commentary" => Some(Self::Commentary),
            "final_answer" => Some(Self::FinalAnswer),
            _ => None,
        }
    }
}

/// Stream parser phase decode: absent stays absent, explicit null is
/// `Some(None)`, and malformed values are ignored (upstream
/// `parse_optional_phase`).
fn parse_optional_phase(value: Option<&Value>) -> Option<Option<MessagePhase>> {
    let value = value?;
    if value.is_null() {
        return Some(None);
    }
    MessagePhase::parse(value).map(Some)
}

fn message_phase_native(id: &str, phase: Option<Option<MessagePhase>>) -> Value {
    let mut native = Map::new();
    native.insert("itemId".to_string(), Value::String(id.to_string()));
    if let Some(phase) = phase {
        native.insert(
            "phase".to_string(),
            phase.map_or(Value::Null, |phase| {
                Value::String(phase.as_str().to_string())
            }),
        );
    }
    Value::Object(native)
}

/// Strictly decode assistant text metadata from `text_native` for replay:
/// `itemId` must be a string and `phase` must be null or a known phase.
fn decode_assistant_text_metadata(
    native: Option<&NativeContent>,
    config: &ProviderConfig,
    metadata_key: &str,
) -> Result<(Option<String>, Option<Option<MessagePhase>>), ProviderError> {
    let Some(native) = native.filter(|native| native.can_replay(config, metadata_key)) else {
        return Ok((None, None));
    };
    let Some(map) = native.native.as_ref().and_then(Value::as_object) else {
        return Ok((None, None));
    };
    let item_id = match map.get("itemId") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) => Some(id.clone()),
        Some(_) => {
            return Err(invalid_request(
                "Invalid message metadata: `itemId` must be a string",
            ));
        }
    };
    let phase = match map.get("phase") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(value) => match MessagePhase::parse(value) {
            Some(phase) => Some(Some(phase)),
            None => {
                return Err(invalid_request(format!(
                    "Invalid assistant message phase `{value}`: expected \"commentary\", \"final_answer\", or null"
                )));
            }
        },
    };
    Ok((item_id, phase))
}

#[derive(Default)]
struct ParsedNativeOptions {
    store: Option<bool>,
    metadata: Option<Value>,
    safety_identifier: Option<String>,
    stream_options: Option<Value>,
    top_logprobs: Option<i64>,
    reasoning_effort: Option<String>,
    reasoning_summary: Option<String>,
    reasoning_mode: Option<String>,
    reasoning_context: Option<String>,
    text_verbosity: Option<String>,
    service_tier: Option<String>,
    truncation: Option<String>,
    allowed_tools: Option<Value>,
    max_tool_calls: Option<i64>,
    parallel_tool_calls: Option<bool>,
    context_management: Option<Vec<Value>>,
    persistent_deadline: Option<String>,
    include_present: bool,
    include: Option<Vec<Value>>,
    top_p: Option<f64>,
    frequency_penalty: Option<f64>,
    presence_penalty: Option<f64>,
    tool_choice: Option<crate::ToolChoice>,
}

fn parse_metadata_field(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let mut metadata = Map::new();
    for (key, value) in object {
        metadata.insert(key.clone(), json!(value.as_str()?));
    }
    Some(Value::Object(metadata))
}

fn parse_stream_options_field(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let include_obfuscation = match object.get("includeObfuscation") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(value)) => Some(*value),
        Some(_) => return None,
    };
    include_obfuscation.map(|value| json!({"include_obfuscation": value}))
}

fn parse_allowed_tools_field(
    value: &Value,
    customs: &HashMap<String, FreeformCustom>,
) -> Option<Value> {
    let object = value.as_object()?;
    let names = object.get("toolNames")?.as_array()?;
    let names: Vec<&str> = names.iter().map(Value::as_str).collect::<Option<_>>()?;
    if names.is_empty() {
        return None;
    }
    let mode = match object.get("mode") {
        None | Some(Value::Null) => "auto",
        Some(Value::String(mode)) if matches!(mode.as_str(), "auto" | "none" | "required") => {
            mode.as_str()
        }
        Some(_) => return None,
    };
    let tools: Vec<Value> = names
        .into_iter()
        .map(|name| {
            json!({
                "type": if customs.contains_key(name) { "custom" } else { "function" },
                "name": name,
            })
        })
        .collect();
    Some(json!({
        "type": "allowed_tools",
        "mode": mode,
        "tools": tools,
    }))
}

fn parse_context_management_field(value: &Value) -> Result<Vec<Value>, ProviderError> {
    let items = value
        .as_array()
        .ok_or_else(|| invalid_request("OpenAI Responses contextManagement must be an array"))?;
    let mut output = Vec::with_capacity(items.len());
    for item in items {
        let object = item.as_object().ok_or_else(|| {
            invalid_request("OpenAI Responses contextManagement entries must be objects")
        })?;
        if object.get("type").and_then(Value::as_str) != Some("compaction") {
            return Err(invalid_request(
                "OpenAI Responses contextManagement entries must have type compaction",
            ));
        }
        let mut edit = Map::new();
        edit.insert("type".to_string(), json!("compaction"));
        match object.get("compactThreshold") {
            None | Some(Value::Null) => {}
            Some(value) => {
                let threshold = value
                    .as_i64()
                    .filter(|threshold| *threshold > 0)
                    .ok_or_else(|| {
                        invalid_request(
                            "OpenAI Responses contextManagement compactThreshold must be a positive integer",
                        )
                    })?;
                edit.insert("compact_threshold".to_string(), json!(threshold));
            }
        }
        output.push(Value::Object(edit));
    }
    Ok(output)
}

fn parse_persistent_reasoning(native: Option<&Value>) -> Result<Option<String>, ProviderError> {
    let Some(experimental) = native.and_then(|native| native.get("experimental")) else {
        return Ok(None);
    };
    if experimental.is_null() {
        return Ok(None);
    }
    let object = experimental
        .as_object()
        .ok_or_else(|| invalid_request("OpenAI Responses experimental options are invalid"))?;
    let Some(persistent) = object.get("persistentReasoning") else {
        return Ok(None);
    };
    if persistent.is_null() {
        return Ok(None);
    }
    let persistent = persistent.as_object().ok_or_else(|| {
        invalid_request("OpenAI Responses experimental.persistentReasoning is invalid")
    })?;
    let deadline = persistent
        .get("deadline")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            invalid_request("OpenAI Responses experimental.persistentReasoning.deadline is invalid")
        })?;
    Ok(Some(deadline.to_string()))
}

fn parse_native_options(
    native: Option<&Value>,
    customs: &HashMap<String, FreeformCustom>,
) -> Result<ParsedNativeOptions, ProviderError> {
    let mut parsed = ParsedNativeOptions {
        persistent_deadline: parse_persistent_reasoning(native)?,
        ..ParsedNativeOptions::default()
    };
    let Some(object) = native.and_then(Value::as_object) else {
        return Ok(parsed);
    };
    if let Some(value) = object.get("store") {
        parsed.store = value.as_bool();
    }
    if let Some(value) = object.get("metadata") {
        parsed.metadata = parse_metadata_field(value);
    }
    if let Some(value) = object.get("safetyIdentifier") {
        parsed.safety_identifier = value
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_string);
    }
    if let Some(value) = object.get("streamOptions") {
        parsed.stream_options = parse_stream_options_field(value);
    }
    if let Some(value) = object.get("topLogprobs") {
        parsed.top_logprobs = value.as_i64().filter(|value| (0..=20).contains(value));
    }
    if let Some(value) = object.get("reasoningEffort") {
        parsed.reasoning_effort = value
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_string);
    }
    if let Some(Value::String(value)) = object.get("reasoningSummary")
        && matches!(value.as_str(), "auto" | "concise" | "detailed")
    {
        parsed.reasoning_summary = Some(value.clone());
    }
    if let Some(Value::String(value)) = object.get("reasoningMode") {
        parsed.reasoning_mode = Some(value.clone());
    }
    if let Some(Value::String(value)) = object.get("reasoningContext") {
        parsed.reasoning_context = Some(value.clone());
    }
    if let Some(value) = object.get("textVerbosity") {
        parsed.text_verbosity = value
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_string);
    }
    if let Some(value) = object.get("serviceTier") {
        parsed.service_tier = value
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_string);
    }
    if let Some(Value::String(value)) = object.get("truncation")
        && matches!(value.as_str(), "auto" | "disabled")
    {
        parsed.truncation = Some(value.clone());
    }
    if let Some(value) = object.get("allowedTools") {
        parsed.allowed_tools = parse_allowed_tools_field(value, customs);
    }
    if let Some(value) = object.get("maxToolCalls") {
        parsed.max_tool_calls = value.as_i64();
    }
    if let Some(value) = object.get("parallelToolCalls") {
        parsed.parallel_tool_calls = value.as_bool();
    }
    if let Some(value) = object.get("contextManagement") {
        parsed.context_management = Some(parse_context_management_field(value)?);
    }
    if let Some(value) = object.get("include") {
        parsed.include_present = true;
        if let Some(items) = value.as_array()
            && items.iter().all(Value::is_string)
            && !items.is_empty()
        {
            parsed.include = Some(items.clone());
        }
    }
    parsed.top_p = object.get("topP").and_then(Value::as_f64);
    parsed.frequency_penalty = object.get("frequencyPenalty").and_then(Value::as_f64);
    parsed.presence_penalty = object.get("presencePenalty").and_then(Value::as_f64);
    if let Some(tool_choice) = object.get("toolChoice") {
        parsed.tool_choice = Some(crate::parse_tool_choice(tool_choice)?);
    }
    Ok(parsed)
}

pub(crate) fn build_body(input: &RequestBody<'_>) -> Result<Value, ProviderError> {
    let policy = crate::cache::validate(&input.cache, "OpenAI Responses").map_err(|message| {
        ProviderError::HttpStatus {
            status: 400,
            body: message,
            retry_after: None,
            retryable: None,
        }
    })?;
    let options = parse_native_options(input.native, input.customs)?;
    if options.persistent_deadline.is_some() && options.truncation.as_deref() == Some("auto") {
        return Err(invalid_request(
            "OpenAI persistent reasoning requires truncation: \"disabled\"",
        ));
    }
    let mut items: Vec<Value> = Vec::new();
    let mut custom_calls: HashMap<String, bool> = HashMap::new();
    for (index, message) in input.messages.iter().enumerate() {
        match message.role.as_str() {
            "system" => {
                let text = message.content.clone().unwrap_or_default();
                if index == 0 && text.is_empty() {
                    continue;
                }
                items.push(json!({
                    "type": "message",
                    "role": "developer",
                    "content": text,
                }));
            }
            "user" => {
                let mut content = Vec::new();
                let mut text = message.content.clone().unwrap_or_default();
                for image in &message.images {
                    if !image.note.is_empty() {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str("- ");
                        text.push_str(&image.note);
                    }
                }
                if !text.is_empty() {
                    content.push(json!({"type": "input_text", "text": text}));
                }
                for image in &message.images {
                    content.push(lower_image_part(image, input.config)?);
                }
                if !content.is_empty() {
                    items.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": content,
                    }));
                }
            }
            "assistant" => {
                if let Some(compaction) = &message.compaction {
                    if compaction.provider != input.config.mode
                        || compaction
                            .encrypted
                            .as_deref()
                            .is_none_or(|encrypted| encrypted.is_empty())
                    {
                        return Err(invalid_request(
                            "Compaction state must be replayed to its originating provider and API",
                        ));
                    }
                    let mut item = Map::new();
                    item.insert("type".to_string(), json!("compaction"));
                    if let Some(id) = &compaction.id
                        && !id.is_empty()
                    {
                        item.insert("id".to_string(), json!(id));
                    }
                    item.insert(
                        "encrypted_content".to_string(),
                        json!(compaction.encrypted.clone().unwrap_or_default()),
                    );
                    items.push(Value::Object(item));
                }
                let mut reasoning_indices: HashMap<String, usize> = HashMap::new();
                for part in &message.reasoning {
                    let Some(item) = lower_reasoning(part, input.config) else {
                        continue;
                    };
                    let id = item.get("id").and_then(Value::as_str).map(str::to_string);
                    if let Some(id) = id.as_deref()
                        && let Some(&index) = reasoning_indices.get(id)
                        && let Some(existing) = items[index].as_object_mut()
                    {
                        if let Some(summary) = item.get("summary").and_then(Value::as_array)
                            && let Some(target) =
                                existing.get_mut("summary").and_then(Value::as_array_mut)
                        {
                            target.extend(summary.iter().cloned());
                        }
                        if let Some(Value::String(encrypted)) = item.get("encrypted_content") {
                            existing.insert(
                                "encrypted_content".to_string(),
                                Value::String(encrypted.clone()),
                            );
                        }
                        continue;
                    }
                    if let Some(id) = id {
                        reasoning_indices.insert(id, items.len());
                    }
                    items.push(Value::Object(item));
                }
                if let Some(text) = message.content.as_deref()
                    && !text.is_empty()
                {
                    let metadata_key =
                        crate::metadata_key(ProviderProtocol::OpenAiResponses, input.config);
                    let (item_id, phase) = decode_assistant_text_metadata(
                        message.text_native.as_ref(),
                        input.config,
                        &metadata_key,
                    )?;
                    let mut item = Map::new();
                    item.insert("type".to_string(), json!("message"));
                    if let Some(id) = item_id {
                        item.insert("id".to_string(), json!(id));
                    }
                    item.insert("role".to_string(), json!("assistant"));
                    item.insert("status".to_string(), json!("completed"));
                    item.insert(
                        "content".to_string(),
                        json!([{"type": "output_text", "text": text}]),
                    );
                    if let Some(phase) = phase {
                        item.insert(
                            "phase".to_string(),
                            phase.map_or(Value::Null, |phase| json!(phase.as_str())),
                        );
                    }
                    items.push(Value::Object(item));
                }
                for image in &message.images {
                    items.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": [lower_image_part(image, input.config)?],
                    }));
                }
                if let Some(calls) = &message.tool_calls {
                    for call in calls {
                        if call.provider_executed {
                            lower_hosted_tool_call(call, input, &mut items)?;
                            continue;
                        }
                        let raw = call.function.arguments.trim();
                        let parsed = if raw.is_empty() {
                            json!({})
                        } else {
                            serde_json::from_str::<Value>(raw).unwrap_or_else(|_| json!({}))
                        };
                        if let Some(custom) = input.customs.get(&call.function.name) {
                            custom_calls.insert(call.id.clone(), true);
                            let raw_input =
                                crate::freeform_raw(&parsed, call.custom_header.as_deref(), custom);
                            items.push(json!({
                                "type": "custom_tool_call",
                                "call_id": call.id,
                                "name": call.function.name,
                                "input": raw_input,
                                "status": "completed",
                            }));
                        } else {
                            custom_calls.insert(call.id.clone(), false);
                            items.push(json!({
                                "type": "function_call",
                                "call_id": call.id,
                                "name": call.function.name,
                                "arguments": js_json(&parsed),
                                "status": "completed",
                            }));
                        }
                    }
                }
            }
            "tool" => {
                let call_id = message.tool_call_id.clone().unwrap_or_default();
                let output = message.content.clone().unwrap_or_default();
                let custom = custom_calls.get(&call_id).copied().unwrap_or(false);
                items.push(json!({
                    "type": if custom { "custom_tool_call_output" } else { "function_call_output" },
                    "call_id": call_id,
                    "output": output,
                }));
            }
            _ => {}
        }
    }

    let mut body = Map::new();
    body.insert("model".to_string(), json!(input.config.model));
    body.insert("input".to_string(), Value::Array(items));
    body.insert("store".to_string(), json!(options.store.unwrap_or(false)));
    if options.include_present {
        if let Some(include) = &options.include {
            body.insert("include".to_string(), Value::Array(include.clone()));
        }
    } else {
        body.insert(
            "include".to_string(),
            json!(["reasoning.encrypted_content"]),
        );
    }
    body.insert("stream".to_string(), json!(true));
    if let Some(max_tokens) = input.max_output_tokens {
        body.insert("max_output_tokens".to_string(), json!(max_tokens));
    }
    body.insert("temperature".to_string(), json!(input.temperature));
    for (field, value) in [
        ("top_p", options.top_p),
        ("frequency_penalty", options.frequency_penalty),
        ("presence_penalty", options.presence_penalty),
    ] {
        if let Some(value) = value {
            body.insert(field.to_string(), json!(value));
        }
    }
    if let Some(metadata) = options.metadata {
        body.insert("metadata".to_string(), metadata);
    }
    if let Some(safety_identifier) = options.safety_identifier {
        body.insert("safety_identifier".to_string(), json!(safety_identifier));
    }
    if let Some(stream_options) = options.stream_options {
        body.insert("stream_options".to_string(), stream_options);
    }
    if let Some(top_logprobs) = options.top_logprobs {
        body.insert("top_logprobs".to_string(), json!(top_logprobs));
    }
    if let Some(truncation) = options.truncation.clone() {
        body.insert("truncation".to_string(), json!(truncation));
    }
    if let Some(service_tier) = options.service_tier.clone() {
        body.insert("service_tier".to_string(), json!(service_tier));
    }
    if let Some(max_tool_calls) = options.max_tool_calls {
        body.insert("max_tool_calls".to_string(), json!(max_tool_calls));
    }
    if let Some(parallel_tool_calls) = options.parallel_tool_calls {
        body.insert(
            "parallel_tool_calls".to_string(),
            json!(parallel_tool_calls),
        );
    }
    if let Some(context_management) = options.context_management.clone() {
        body.insert(
            "context_management".to_string(),
            Value::Array(context_management),
        );
    }
    let persistent = options.persistent_deadline.as_deref();
    let effort = if persistent.is_some() {
        None
    } else {
        options.reasoning_effort.clone().or_else(|| {
            input
                .effort
                .and_then(normalize_reasoning_effort)
                .map(str::to_string)
        })
    };
    let mut reasoning = Map::new();
    if let Some(effort) = effort {
        reasoning.insert("effort".to_string(), json!(effort));
    }
    if let Some(summary) = options.reasoning_summary.clone() {
        reasoning.insert("summary".to_string(), json!(summary));
    }
    if let Some(mode) = options.reasoning_mode.clone() {
        reasoning.insert("mode".to_string(), json!(mode));
    }
    if let Some(context) = options.reasoning_context.clone() {
        reasoning.insert("context".to_string(), json!(context));
    }
    if let Some(deadline) = persistent {
        reasoning.insert(
            "experimental".to_string(),
            json!({"persistent": {"deadline": deadline}}),
        );
    }
    if !reasoning.is_empty() {
        body.insert("reasoning".to_string(), Value::Object(reasoning));
    }
    if let Some(verbosity) = options
        .text_verbosity
        .clone()
        .or_else(|| input.verbosity.map(str::to_string))
        .filter(|verbosity| !verbosity.is_empty())
    {
        body.insert("text".to_string(), json!({"verbosity": verbosity}));
    }
    if !matches!(input.cache, CacheSetting::None)
        && let Some(affinity) = input.affinity
    {
        let key: String = affinity.chars().take(64).collect();
        body.insert("prompt_cache_key".to_string(), json!(key));
    }
    if let Some(ttl) = policy.ttl.as_deref() {
        if ttl == "24h" {
            body.insert("prompt_cache_retention".to_string(), json!(ttl));
        } else {
            body.insert("prompt_cache_options".to_string(), json!({"ttl": ttl}));
        }
    }
    if !input.tools.is_empty() || persistent.is_some() {
        let mut tools = input.tools.to_vec();
        if persistent.is_some() {
            tools.push(json!({"type": "clock"}));
        }
        body.insert("tools".to_string(), Value::Array(tools));
    }
    if !input.tools.is_empty() {
        if let Some(allowed_tools) = options.allowed_tools {
            body.insert("tool_choice".to_string(), allowed_tools);
        } else if let Some(choice) = &options.tool_choice {
            let value = match choice {
                crate::ToolChoice::Auto { .. } => json!("auto"),
                crate::ToolChoice::None { .. } => json!("none"),
                crate::ToolChoice::Required { .. } => json!("required"),
                crate::ToolChoice::Tool { name, .. } => json!({
                    "type": if input.customs.contains_key(name) { "custom" } else { "function" },
                    "name": name,
                }),
            };
            body.insert("tool_choice".to_string(), value);
        }
    }
    Ok(Value::Object(body))
}

fn responses_hosted_tool_name(item_type: &str, xai: bool) -> Option<&'static str> {
    Some(match item_type {
        "web_search_call" => "web_search",
        "file_search_call" => "file_search",
        "code_interpreter_call" => "code_interpreter",
        "mcp_call" => "mcp",
        "image_generation_call" => "image_generation",
        "x_search_call" if xai => "x_search",
        "web_search_preview_call" if !xai => "web_search_preview",
        "computer_call" if !xai => "computer_use",
        "video_metadata_call"
        | "video_metadata_call_output"
        | "video_read_call"
        | "video_read_call_output"
            if !xai =>
        {
            "video_read"
        }
        "reasoning_deadline" if !xai => "reasoning_deadline",
        "current_time_reminder" if !xai => "current_time_reminder",
        "clock_call" | "clock_call_output" if !xai => "clock",
        _ => return None,
    })
}

fn insert_if_present(output: &mut Map<String, Value>, key: &str, item: &Map<String, Value>) {
    if let Some(value) = item.get(key) {
        output.insert(key.to_string(), value.clone());
    }
}

fn responses_hosted_tool_input(item_type: &str, item: &Map<String, Value>) -> Value {
    let mut output = Map::new();
    match item_type {
        "web_search_call" | "web_search_preview_call" | "computer_call" | "x_search_call" => {
            return item
                .get("action")
                .cloned()
                .filter(|action| !action.is_null())
                .unwrap_or_else(|| json!({}));
        }
        "file_search_call" => {
            let queries = item
                .get("queries")
                .cloned()
                .filter(|queries| !queries.is_null())
                .unwrap_or_else(|| json!([]));
            output.insert("queries".to_string(), queries);
        }
        "code_interpreter_call" => {
            insert_if_present(&mut output, "code", item);
            insert_if_present(&mut output, "container_id", item);
        }
        "mcp_call" => {
            insert_if_present(&mut output, "server_label", item);
            insert_if_present(&mut output, "name", item);
            insert_if_present(&mut output, "arguments", item);
        }
        "image_generation_call" => {}
        "video_metadata_call" | "video_read_call" => {
            for (key, value) in item {
                if key != "id" && key != "type" {
                    output.insert(key.clone(), value.clone());
                }
            }
        }
        "video_metadata_call_output"
        | "video_read_call_output"
        | "clock_call"
        | "clock_call_output" => {
            insert_if_present(&mut output, "call_id", item);
        }
        "reasoning_deadline" => {
            insert_if_present(&mut output, "deadline", item);
            if let Some(reason) = item.get("reason").filter(|reason| !reason.is_null()) {
                output.insert("reason".to_string(), reason.clone());
            }
        }
        "current_time_reminder" => {
            insert_if_present(&mut output, "current_time", item);
        }
        _ => {}
    }
    Value::Object(output)
}

fn hosted_image_generation_result(
    item: &Map<String, Value>,
) -> Result<(Value, bool, Option<String>), ProviderError> {
    let malformed = || ProviderError::InvalidOutput {
        message: "OpenAI Responses returned a malformed image_generation_call item".to_string(),
        status: Some(200),
    };
    // Upstream `ImageGenerationCallItem`: result/output_format are optional
    // nullable strings; unknown fields (status, revised_prompt, ...) are
    // ignored by the struct schema.
    let result = match item.get("result") {
        None | Some(Value::Null) => None,
        Some(Value::String(result)) => Some(result.as_str()),
        Some(_) => return Err(malformed()),
    };
    let output_format = match item.get("output_format") {
        None | Some(Value::Null) => None,
        Some(Value::String(format)) => Some(format.as_str()),
        Some(_) => return Err(malformed()),
    };
    if let Some(result) = result.filter(|result| !result.is_empty()) {
        base64::engine::general_purpose::STANDARD
            .decode(result)
            .map_err(|_| ProviderError::InvalidOutput {
                message: "OpenAI Responses returned invalid image base64".to_string(),
                status: Some(200),
            })?;
        let format = output_format.unwrap_or("png");
        let content = json!([{
            "type": "file",
            "uri": format!("data:image/{format};base64,{result}"),
            "mime": format!("image/{format}"),
        }]);
        return Ok((content, false, Some("content".to_string())));
    }
    if let Some(error) = item.get("error").filter(|error| !error.is_null()) {
        return Ok((error.clone(), true, None));
    }
    Ok((Value::Object(item.clone()), false, None))
}

fn optional_string_field(item: &Map<String, Value>, key: &str) -> bool {
    item.get(key).is_none_or(Value::is_string)
}

fn optional_null_string_field(item: &Map<String, Value>, key: &str) -> bool {
    item.get(key)
        .is_none_or(|value| value.is_null() || value.is_string())
}

fn optional_null_object_field(item: &Map<String, Value>, key: &str) -> bool {
    item.get(key)
        .is_none_or(|value| value.is_null() || value.is_object())
}

fn optional_array_strings_field(item: &Map<String, Value>, key: &str) -> bool {
    item.get(key).is_none_or(|value| {
        value
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string))
    })
}

fn optional_array_objects_field(item: &Map<String, Value>, key: &str) -> bool {
    item.get(key).is_none_or(|value| {
        value
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_object))
    })
}

fn optional_null_array_objects_field(item: &Map<String, Value>, key: &str) -> bool {
    item.get(key).is_none_or(|value| {
        value.is_null()
            || value
                .as_array()
                .is_some_and(|items| items.iter().all(Value::is_object))
    })
}

fn required_string_field(item: &Map<String, Value>, key: &str) -> bool {
    item.get(key).is_some_and(Value::is_string)
}

fn is_valid_common_hosted_item(item_type: &str, item: &Map<String, Value>) -> bool {
    match item_type {
        "web_search_call" => {
            optional_string_field(item, "status") && optional_null_object_field(item, "action")
        }
        "file_search_call" => {
            optional_string_field(item, "status")
                && optional_array_strings_field(item, "queries")
                && optional_null_array_objects_field(item, "results")
        }
        "code_interpreter_call" => {
            optional_string_field(item, "status")
                && optional_null_string_field(item, "code")
                && optional_null_string_field(item, "container_id")
                && optional_null_array_objects_field(item, "outputs")
        }
        "mcp_call" => {
            optional_string_field(item, "status")
                && optional_string_field(item, "server_label")
                && optional_string_field(item, "name")
                && optional_string_field(item, "arguments")
                && optional_null_string_field(item, "output")
        }
        _ => false,
    }
}

fn is_valid_openai_hosted_extension(item_type: &str, item: &Map<String, Value>) -> bool {
    match item_type {
        "reasoning_deadline" => required_string_field(item, "deadline"),
        "current_time_reminder" => required_string_field(item, "current_time"),
        "clock_call" | "clock_call_output" => required_string_field(item, "call_id"),
        "video_metadata_call"
        | "video_metadata_call_output"
        | "video_read_call"
        | "video_read_call_output" => required_string_field(item, "call_id"),
        "computer_call" => {
            optional_string_field(item, "status")
                && optional_string_field(item, "call_id")
                && optional_null_object_field(item, "action")
                && optional_array_objects_field(item, "pending_safety_checks")
        }
        "web_search_preview_call" => {
            optional_string_field(item, "status") && optional_null_object_field(item, "action")
        }
        "image_generation_call" => {
            optional_string_field(item, "status")
                && optional_null_string_field(item, "result")
                && item
                    .get("output_format")
                    .is_none_or(|format| matches!(format.as_str(), Some("png" | "jpeg" | "webp")))
                && optional_null_string_field(item, "revised_prompt")
        }
        _ => false,
    }
}

fn is_valid_xai_hosted_extension(item_type: &str, item: &Map<String, Value>) -> bool {
    match item_type {
        "x_search_call" => {
            optional_string_field(item, "status") && optional_null_object_field(item, "action")
        }
        "image_generation_call" => optional_string_field(item, "status"),
        _ => false,
    }
}

fn is_replayable_responses_hosted_item(
    item_type: &str,
    item: &Map<String, Value>,
    xai: bool,
) -> bool {
    if is_valid_common_hosted_item(item_type, item) {
        return true;
    }
    if xai {
        is_valid_xai_hosted_extension(item_type, item)
    } else {
        is_valid_openai_hosted_extension(item_type, item)
    }
}

fn valid_responses_hosted_item_id(id: &str) -> bool {
    id.find('_')
        .is_some_and(|index| index > 0 && index < id.len() - 1)
}

fn hosted_tool_result_text(result: &HostedToolResult) -> String {
    if result.result_type.as_deref() == Some("text") {
        return result.content.as_str().unwrap_or_default().to_string();
    }
    if result.is_error || result.result_type.is_none() {
        return serde_json::to_string(&result.content).unwrap_or_else(|_| "null".to_string());
    }
    result.content.to_string()
}

fn responses_media_detail(
    image: &crate::ImagePart,
    config: &ProviderConfig,
) -> Result<Option<String>, ProviderError> {
    let key = crate::metadata_key(ProviderProtocol::OpenAiResponses, config);
    let Some(native) = image
        .native
        .as_ref()
        .filter(|native| native.can_replay(config, &key))
        .and_then(|native| native.native.as_ref())
        .and_then(Value::as_object)
    else {
        return Ok(None);
    };
    match native.get("detail") {
        None => Ok(None),
        Some(Value::String(detail)) => Ok(Some(detail.clone())),
        Some(_) => Err(invalid_request(
            "OpenAI Responses media detail must be a string",
        )),
    }
}

pub(crate) fn is_xai_responses(config: &ProviderConfig) -> bool {
    matches!(
        config.mode.to_ascii_lowercase().as_str(),
        "xai" | "x-ai" | "xai-responses"
    )
}

fn lower_hosted_tool_result_content(
    content: &Value,
    config: &ProviderConfig,
    out: &mut Vec<Value>,
) -> Result<(), ProviderError> {
    let Some(items) = content.as_array() else {
        out.push(json!({"type": "input_text", "text": content.to_string()}));
        return Ok(());
    };
    for item in items {
        match item.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    out.push(json!({"type": "input_text", "text": text}));
                }
            }
            Some("file") => {
                let image = crate::ImagePart {
                    url: item
                        .get("uri")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    note: item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    mime_type: item.get("mime").and_then(Value::as_str).map(str::to_string),
                    native: None,
                };
                out.push(lower_image_part(&image, config)?);
            }
            _ => out.push(json!({"type": "input_text", "text": item.to_string()})),
        }
    }
    Ok(())
}

fn lower_hosted_tool_call(
    call: &ToolCall,
    input: &RequestBody<'_>,
    items: &mut Vec<Value>,
) -> Result<(), ProviderError> {
    let Some(result) = call.hosted_result.as_deref() else {
        return Ok(());
    };
    let expected_id = result
        .native
        .as_ref()
        .and_then(|native| native.get("itemId"))
        .and_then(Value::as_str)
        .filter(|id| valid_responses_hosted_item_id(id));
    let current_key = crate::metadata_key(ProviderProtocol::OpenAiResponses, input.config);
    let xai = is_xai_responses(input.config);
    if result.result_type.is_none()
        && !result.is_error
        && result.metadata_key.as_deref() == Some(current_key.as_str())
        && let Some(item) = result.content.as_object()
        && item.get("id").and_then(Value::as_str) == expected_id
        && item
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|item_type| is_replayable_responses_hosted_item(item_type, item, xai))
    {
        items.push(Value::Object(item.clone()));
        return Ok(());
    }
    let content = if result.result_type.as_deref() == Some("content") {
        let mut lowered = Vec::new();
        lower_hosted_tool_result_content(&result.content, input.config, &mut lowered)?;
        lowered
    } else {
        vec![json!({
            "type": "input_text",
            "text": hosted_tool_result_text(result),
        })]
    };
    items.push(json!({"type": "message", "role": "user", "content": content}));
    Ok(())
}

fn lower_image_part(
    image: &crate::ImagePart,
    config: &ProviderConfig,
) -> Result<Value, ProviderError> {
    let inline_required = |route: &str| {
        invalid_request(format!(
            "{route} requires inline media (bytes or base64); url sources must be materialized first"
        ))
    };
    let mime = crate::image_effective_mime(image)
        .filter(|mime| !mime.trim().is_empty())
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let lower_mime = mime.to_ascii_lowercase();
    let inline = crate::image_inline_parts(image)
        .map(|(mime, data)| crate::normalized_data_url(&mime, &data));
    let remote = crate::image_remote_url(image);

    if lower_mime.starts_with("audio/")
        && let Some(data_url) = &inline
    {
        let mut item = json!({"type": "input_audio", "audio_url": data_url});
        if lower_mime == "audio/pcm" {
            item["format"] = json!({"type": "audio/pcm"});
        }
        return Ok(item);
    }

    if is_xai_responses(config) && lower_mime.starts_with("video/") {
        let filename = if image.note.is_empty() {
            "file"
        } else {
            image.note.as_str()
        };
        if let Some(url) = remote.as_deref() {
            return Ok(json!({
                "type": "input_file",
                "filename": filename,
                "file_url": url,
            }));
        }
        if let Some(data_url) = inline.as_deref() {
            return Ok(json!({
                "type": "input_file",
                "filename": filename,
                "file_data": data_url,
            }));
        }
        return Err(inline_required("xAI Responses"));
    }

    let detail = responses_media_detail(image, config)?;
    let location = match (remote, inline) {
        (Some(url), _) => url,
        (None, Some(data_url)) => data_url,
        (None, None) => return Err(inline_required("OpenAI Responses")),
    };
    if !lower_mime.starts_with("image/") {
        if lower_mime.starts_with("video/") {
            return Ok(json!({"type": "input_video", "video_url": location}));
        }
        if crate::image_remote_url(image).is_some() {
            let mut item = json!({"type": "input_file", "file_url": location});
            if let Some(detail) = &detail {
                item["detail"] = json!(detail);
            }
            return Ok(item);
        }
        let filename = if !image.note.is_empty() {
            image.note.as_str()
        } else if lower_mime == "application/pdf" {
            "document.pdf"
        } else {
            "file"
        };
        let mut item = json!({
            "type": "input_file",
            "filename": filename,
            "file_data": location,
        });
        if let Some(detail) = &detail {
            item["detail"] = json!(detail);
        }
        return Ok(item);
    }
    Ok(json!({
        "type": "input_image",
        "image_url": location,
        "detail": detail.unwrap_or_else(|| "auto".to_string()),
    }))
}

fn compaction_invalid(message: impl Into<String>) -> ProviderError {
    ProviderError::InvalidOutput {
        message: message.into(),
        status: Some(200),
    }
}

/// `/responses/compact` accepts the smaller `ResponsesCompaction.Body` contract.
pub(crate) fn compact_endpoint_body(mut body: Value) -> Result<Value, ProviderError> {
    let object = body
        .as_object_mut()
        .ok_or_else(|| ProviderError::HttpStatus {
            status: 400,
            body: "OpenAI Responses request body must be an object".to_string(),
            retry_after: None,
            retryable: None,
        })?;
    let allowed = [
        "model",
        "input",
        "instructions",
        "previous_response_id",
        "service_tier",
        "reasoning",
        "text",
        "include",
        "parallel_tool_calls",
        "tools",
        "prompt_cache_key",
        "prompt_cache_retention",
        "prompt_cache_options",
    ];
    object.retain(|key, _| allowed.contains(&key.as_str()));
    Ok(body)
}

/// Trigger compaction appends a native `compaction_trigger` control item
/// to the complete canonical request; tools, instructions, controls, and
/// cache settings are preserved (upstream `OpenAIResponses.checkpointBody`).
pub(crate) fn compact_trigger_body(mut body: Value) -> Result<Value, ProviderError> {
    let object = body
        .as_object_mut()
        .ok_or_else(|| ProviderError::HttpStatus {
            status: 400,
            body: "OpenAI Responses request body must be an object".to_string(),
            retry_after: None,
            retryable: None,
        })?;
    if let Some(input) = object.get_mut("input").and_then(Value::as_array_mut) {
        input.push(json!({"type": "compaction_trigger"}));
    } else {
        return Err(ProviderError::HttpStatus {
            status: 400,
            body: "OpenAI Responses checkpoint request requires an input array".to_string(),
            retry_after: None,
            retryable: None,
        });
    }
    Ok(body)
}

fn replay_media_image(url: &str, fallback_mime: &str) -> ImagePart {
    if crate::parse_data_url(url).is_some() {
        ImagePart::new(url, "")
    } else {
        // Media.url / Media.base64 both carry the fallback type; our inline
        // helper treats a declared type with a raw string as base64 and a
        // URL scheme as a remote source.
        ImagePart::new(url, "").with_mime_type(fallback_mime)
    }
}

fn scoped_detail(detail: Option<&str>, config: &ProviderConfig) -> Option<NativeContent> {
    detail.map(|detail| {
        NativeContent::new(
            json!({"detail": detail}),
            config.mode.clone(),
            config.model.clone(),
            crate::metadata_key(ProviderProtocol::OpenAiResponses, config),
        )
    })
}

/// Parses the JSON returned by `/responses/compact`.
pub(crate) fn parse_compaction_response(
    value: &Value,
    config: &ProviderConfig,
) -> Result<CompactionResponse, ProviderError> {
    let invalid = || compaction_invalid("Invalid compaction response");
    let object = value.as_object().ok_or_else(invalid)?;
    if object.get("object").and_then(Value::as_str) != Some("response.compaction") {
        return Err(invalid());
    }
    let output = object
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    let metadata_key = crate::metadata_key(ProviderProtocol::OpenAiResponses, config);
    let mut messages = Vec::new();
    let mut saw_compaction = false;
    for item in output {
        let item = item.as_object().ok_or_else(invalid)?;
        let kind = item
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        match kind {
            "compaction" => {
                let encrypted = item
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid)?;
                let id = match item.get("id") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(id)) => Some(id.clone()),
                    Some(_) => return Err(invalid()),
                };
                saw_compaction = true;
                messages.push(ChatMessage::assistant("").with_compaction(Some(
                    ChatCompaction::encrypted(config.mode.clone(), id, encrypted),
                )));
            }
            "reasoning" => {
                let id = match item.get("id") {
                    None => None,
                    Some(Value::String(id)) => Some(id.as_str()),
                    Some(_) => return Err(invalid()),
                };
                let summary = item
                    .get("summary")
                    .and_then(Value::as_array)
                    .ok_or_else(invalid)?;
                let encrypted = match item.get("encrypted_content") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(value)) => Some(value.as_str()),
                    Some(_) => return Err(invalid()),
                };
                let summary = if summary.is_empty() {
                    vec![String::new()]
                } else {
                    let mut texts = Vec::new();
                    for part in summary {
                        let part = part.as_object().ok_or_else(invalid)?;
                        if part.get("type").and_then(Value::as_str) != Some("summary_text") {
                            return Err(invalid());
                        }
                        let text = part
                            .get("text")
                            .and_then(Value::as_str)
                            .ok_or_else(invalid)?;
                        texts.push(text.to_string());
                    }
                    texts
                };
                let mut native = Map::new();
                if let Some(id) = id {
                    native.insert("itemId".to_string(), json!(id));
                }
                if let Some(encrypted) = encrypted {
                    native.insert("reasoningEncryptedContent".to_string(), json!(encrypted));
                }
                let native = Value::Object(native);
                let parts: Vec<ReasoningPart> = summary
                    .into_iter()
                    .map(|text| {
                        ReasoningPart::new(text)
                            .with_native(native.clone())
                            .with_scope(
                                config.mode.clone(),
                                config.model.clone(),
                                metadata_key.clone(),
                            )
                    })
                    .collect();
                messages.push(ChatMessage::assistant("").with_reasoning(parts));
            }
            "message" => {
                let role = item
                    .get("role")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid)?;
                if let Some(id) = item.get("id")
                    && !id.is_string()
                {
                    return Err(invalid());
                }
                if let Some(status) = item.get("status")
                    && !status.is_string()
                {
                    return Err(invalid());
                }
                if let Some(phase) = item.get("phase")
                    && !phase.is_null()
                    && !matches!(phase.as_str(), Some("commentary" | "final_answer"))
                {
                    return Err(invalid());
                }
                if role == "developer" {
                    continue;
                }
                let content = item
                    .get("content")
                    .and_then(Value::as_array)
                    .filter(|content| !content.is_empty())
                    .ok_or_else(invalid)?;
                if role == "assistant" {
                    let mut text = String::new();
                    for part in content {
                        let part = part.as_object().ok_or_else(invalid)?;
                        let kind = part.get("type").and_then(Value::as_str);
                        if !matches!(kind, Some("input_text" | "output_text")) {
                            return Err(invalid());
                        }
                        text.push_str(
                            part.get("text")
                                .and_then(Value::as_str)
                                .ok_or_else(invalid)?,
                        );
                    }
                    messages.push(ChatMessage::assistant(text));
                } else if role == "user" {
                    let mut text = String::new();
                    let mut images = Vec::new();
                    for part in content {
                        let part = part.as_object().ok_or_else(invalid)?;
                        match part.get("type").and_then(Value::as_str) {
                            Some("input_text" | "output_text") => {
                                text.push_str(
                                    part.get("text")
                                        .and_then(Value::as_str)
                                        .ok_or_else(invalid)?,
                                );
                            }
                            Some("input_image") => {
                                let url = part
                                    .get("image_url")
                                    .and_then(Value::as_str)
                                    .ok_or_else(invalid)?;
                                let detail = match part.get("detail") {
                                    None => None,
                                    Some(Value::String(value)) => Some(value.as_str()),
                                    Some(_) => return Err(invalid()),
                                };
                                let mut image = replay_media_image(url, "image/*");
                                image.native = scoped_detail(detail, config);
                                images.push(image);
                            }
                            Some("input_file") => {
                                let filename = match part.get("filename") {
                                    None => String::new(),
                                    Some(Value::String(value)) => value.clone(),
                                    Some(_) => return Err(invalid()),
                                };
                                let detail = match part.get("detail") {
                                    None => None,
                                    Some(Value::String(value)) => Some(value.as_str()),
                                    Some(_) => return Err(invalid()),
                                };
                                let file_url = match part.get("file_url") {
                                    None => None,
                                    Some(Value::String(value)) => Some(value.as_str()),
                                    Some(Value::Null) => return Err(invalid()),
                                    Some(_) => return Err(invalid()),
                                };
                                let file_data = match part.get("file_data") {
                                    None => None,
                                    Some(Value::String(value)) => Some(value.as_str()),
                                    Some(_) => return Err(invalid()),
                                };
                                let url = match (file_url, file_data) {
                                    (Some(url), None) | (None, Some(url)) => url,
                                    _ => return Err(invalid()),
                                };
                                let mut image = replay_media_image(url, "application/octet-stream");
                                image.note = filename;
                                image.native = scoped_detail(detail, config);
                                images.push(image);
                            }
                            _ => return Err(invalid()),
                        }
                    }
                    messages.push(if images.is_empty() {
                        ChatMessage::user(text)
                    } else {
                        ChatMessage::user_with_images(text, images)
                    });
                } else {
                    return Err(invalid());
                }
            }
            _ => return Err(invalid()),
        }
    }
    if !saw_compaction {
        return Err(compaction_invalid(
            "Compaction response did not contain a checkpoint",
        ));
    }
    let usage = match object.get("usage") {
        None => None,
        Some(value) if value.is_object() => Some(parse_usage(value)),
        Some(_) => return Err(invalid()),
    };
    Ok(CompactionResponse { messages, usage })
}

/// Parses the raw HTTP body returned by `/responses/compact`. Malformed
/// JSON is terminal `InvalidOutput`, not a retryable transport error.
pub(crate) fn parse_compaction_body(
    text: &str,
    config: &ProviderConfig,
) -> Result<CompactionResponse, ProviderError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|_| compaction_invalid("Invalid compaction response"))?;
    parse_compaction_response(&value, config)
}

/// Trigger-compaction SSE checkpoint collector (upstream
/// `ResponsesCheckpoint`): no generation output escapes, and exactly one
/// encrypted compaction checkpoint must be produced.
pub(crate) struct ResponsesCheckpointParser {
    provider: String,
    response_id: Option<String>,
    output_items: HashMap<u64, String>,
    checkpoints: HashMap<String, ChatCompaction>,
    result: Option<CompactionCheckpointResponse>,
}

impl ResponsesCheckpointParser {
    pub(crate) fn new(provider: String) -> Self {
        Self {
            provider,
            response_id: None,
            output_items: HashMap::new(),
            checkpoints: HashMap::new(),
            result: None,
        }
    }

    fn resolve_item(&mut self, event: &Map<String, Value>, item: &Map<String, Value>) -> String {
        let output_index = event.get("output_index").and_then(Value::as_u64);
        if let Some(index) = output_index
            && let Some(id) = self.output_items.get(&index)
        {
            return id.clone();
        }
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
        let prefix = match item_type {
            "message" => "msg",
            "reasoning" => "rs",
            "function_call" => "fc",
            "custom_tool_call" => "ctc",
            "compaction" => "cmp",
            _ => "item",
        };
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("{prefix}_{}", uuid::Uuid::new_v4().simple()));
        if let Some(index) = output_index {
            self.output_items.insert(index, id.clone());
        }
        id
    }

    fn on_output_item(
        &mut self,
        kind: &str,
        event: &Map<String, Value>,
        item: &Map<String, Value>,
    ) -> Result<(), ProviderError> {
        let output_index = event.get("output_index").and_then(Value::as_u64);
        let resolved = self.resolve_item(event, item);
        if kind == "response.output_item.added" {
            return Ok(());
        }
        if item.get("type").and_then(Value::as_str) != Some("compaction") {
            return Ok(());
        }
        if let Some(index) = output_index
            && self
                .output_items
                .iter()
                .any(|(other, id)| *other != index && *id == resolved)
        {
            return Err(compaction_invalid(
                "Compaction checkpoint appeared in multiple output slots",
            ));
        }
        let encrypted = item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .filter(|encrypted| !encrypted.is_empty())
            .ok_or_else(|| {
                compaction_invalid("Compaction output is missing its encrypted content")
            })?;
        if let Some(previous) = self.checkpoints.get(&resolved) {
            if previous.encrypted.as_deref() != Some(encrypted) {
                return Err(compaction_invalid(
                    "Compaction output changed after completion",
                ));
            }
            return Ok(());
        }
        self.checkpoints.insert(
            resolved.clone(),
            ChatCompaction::encrypted(self.provider.clone(), Some(resolved), encrypted),
        );
        Ok(())
    }

    fn on_completed(&mut self, event: &Map<String, Value>) -> Result<(), ProviderError> {
        let response = event
            .get("response")
            .and_then(Value::as_object)
            .ok_or_else(|| compaction_invalid("Compaction response is missing its response ID"))?;
        let response_id = response
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| compaction_invalid("Compaction response is missing its response ID"))?
            .to_string();
        self.response_id = Some(response_id.clone());
        if let Some(status) = response.get("status")
            && !status.is_null()
            && status.as_str() != Some("completed")
        {
            return Err(compaction_invalid(
                "Compaction response did not complete successfully",
            ));
        }
        match response.get("output") {
            None | Some(Value::Null) => {}
            Some(Value::Array(items)) => {
                for (index, item_value) in items.iter().enumerate() {
                    let item = item_value
                        .as_object()
                        .ok_or_else(|| compaction_invalid("Invalid compaction response"))?;
                    let mut event = Map::new();
                    event.insert(
                        "type".to_string(),
                        Value::String("response.output_item.done".to_string()),
                    );
                    event.insert("output_index".to_string(), json!(index));
                    event.insert("item".to_string(), item_value.clone());
                    self.on_output_item("response.output_item.done", &event, item)?;
                }
            }
            Some(_) => return Err(compaction_invalid("Invalid compaction response")),
        }
        if self.checkpoints.len() != 1 {
            return Err(compaction_invalid(
                "Compaction response must contain exactly one checkpoint",
            ));
        }
        let checkpoint = self.checkpoints.values().next().cloned().ok_or_else(|| {
            compaction_invalid("Compaction response must contain exactly one checkpoint")
        })?;
        let usage = match response.get("usage") {
            None | Some(Value::Null) => None,
            Some(value) if value.is_object() => Some(parse_usage(value)),
            Some(_) => return Err(compaction_invalid("Invalid compaction response")),
        };
        self.result = Some(CompactionCheckpointResponse {
            checkpoint,
            response_id,
            usage,
        });
        Ok(())
    }

    /// Parses one SSE JSON frame; returns true at the terminal event.
    pub(crate) fn parse_event(&mut self, data: &str) -> Result<bool, ProviderError> {
        let trimmed = data.trim();
        if trimmed == "[DONE]" {
            return Ok(false);
        }
        let value: Value = serde_json::from_str(trimmed)
            .map_err(|_| compaction_invalid("Invalid compaction stream event"))?;
        if value.is_null() {
            return Ok(false);
        }
        let mut event = value
            .as_object()
            .cloned()
            .ok_or_else(|| compaction_invalid("Invalid compaction stream event"))?;
        if !event.contains_key("type") {
            if event.get("error").is_some_and(|value| !value.is_null()) {
                event.insert("type".to_string(), Value::String("error".to_string()));
            } else {
                return Ok(false);
            }
        }
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if kind.is_empty() {
            return Ok(false);
        }
        if let Some(response) = event.get("response").and_then(Value::as_object)
            && let Some(id) = response.get("id").and_then(Value::as_str)
            && let Some(existing) = &self.response_id
            && existing != id
        {
            return Err(compaction_invalid(
                "Compaction response ID changed during execution",
            ));
        }
        match kind {
            "response.created" => {
                if let Some(id) = event
                    .get("response")
                    .and_then(Value::as_object)
                    .and_then(|response| response.get("id"))
                    .and_then(Value::as_str)
                {
                    self.response_id = Some(id.to_string());
                }
                Ok(false)
            }
            "error" | "response.failed" => Err(provider_failure(
                &value,
                &event,
                "Compaction request failed",
            )),
            "response.incomplete" => Err(compaction_invalid("Compaction response was incomplete")),
            "response.output_item.added" | "response.output_item.done" => {
                if let Some(item) = event.get("item").and_then(Value::as_object) {
                    self.on_output_item(kind, &event, item)?;
                }
                Ok(false)
            }
            "response.completed" => {
                self.on_completed(&event)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub(crate) fn finish(&self) -> Result<CompactionCheckpointResponse, ProviderError> {
        self.result
            .clone()
            .ok_or_else(|| compaction_invalid("Compaction response ended without a checkpoint"))
    }
}

fn stream_error(message: impl Into<String>) -> ProviderError {
    ProviderError::Stream {
        message: message.into(),
        retry_after: None,
    }
}

fn invalid_event() -> ProviderError {
    stream_error("Invalid OpenAI Responses stream event")
}

#[derive(Default)]
struct ToolState {
    index: usize,
    call_id: String,
    name: String,
    custom: bool,
    raw: String,
    custom_emitted: bool,
    finalized: bool,
}

#[derive(Default)]
pub(crate) struct ResponsesStreamParser {
    xai: bool,
    provider: String,
    completed_compactions: HashSet<String>,
    started: bool,
    output_items: HashMap<u64, String>,
    tools: HashMap<String, ToolState>,
    next_tool_index: usize,
    message_id: Option<String>,
    message_phase: Option<Option<MessagePhase>>,
    open_text: Vec<(String, Value)>,
    reasoning_ids: HashSet<String>,
    reasoning_streamed: HashSet<String>,
    refused: bool,
    has_function_call: bool,
}

impl ResponsesStreamParser {
    pub(crate) fn for_config(config: &ProviderConfig) -> Self {
        Self {
            xai: is_xai_responses(config),
            provider: config.mode.clone(),
            ..Self::default()
        }
    }

    fn mint_id(&mut self, prefix: &str) -> String {
        format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
    }

    fn event_item_id(&self, event: &Map<String, Value>) -> Option<String> {
        let item_id = event.get("item_id").and_then(Value::as_str)?;
        let output_index = event.get("output_index").and_then(Value::as_u64);
        Some(
            output_index
                .and_then(|index| self.output_items.get(&index).cloned())
                .unwrap_or_else(|| item_id.to_string()),
        )
    }

    fn resolve_item_id(&mut self, event: &Map<String, Value>, item: &Map<String, Value>) -> String {
        let output_index = event.get("output_index").and_then(Value::as_u64);
        output_index
            .and_then(|index| self.output_items.get(&index).cloned())
            .or_else(|| {
                item.get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| {
                let prefix = match item.get("type").and_then(Value::as_str) {
                    Some("message") => "msg",
                    Some("reasoning") => "rs",
                    Some("function_call") => "fc",
                    Some("custom_tool_call") => "ctc",
                    Some("compaction") => "cmp",
                    _ => "item",
                };
                self.mint_id(prefix)
            })
    }

    pub(crate) fn parse_event(&mut self, data: &str) -> Result<Vec<ProviderEvent>, ProviderError> {
        let value: Value = serde_json::from_str(data)?;
        let event = value.as_object().ok_or_else(invalid_event)?;
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(invalid_event)?;
        match kind {
            "response.output_text.delta" | "response.output_text.done" => {
                let Some(id) = self.event_item_id(event) else {
                    return Err(stream_error(format!("{kind} is missing item_id")));
                };
                Ok(self.on_output_text(event, kind, &id))
            }
            "response.refusal.delta" | "response.refusal.done" => {
                let value = if kind == "response.refusal.delta" {
                    event.get("delta").and_then(Value::as_str)
                } else {
                    event.get("refusal").and_then(Value::as_str)
                };
                let Some(id) = self.event_item_id(event) else {
                    return Err(stream_error(format!("{kind} is malformed")));
                };
                let Some(text) = value else {
                    return Err(stream_error(format!("{kind} is malformed")));
                };
                Ok(self.on_refusal_text(kind, &id, text))
            }
            "response.reasoning.delta"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_text.delta"
            | "response.reasoning.done"
            | "response.reasoning_summary_text.done"
            | "response.reasoning_text.done" => self.on_reasoning_text(event, kind),
            "response.reasoning_summary_part.added" | "response.reasoning_summary_part.done" => {
                if self.event_item_id(event).is_none() {
                    return Err(stream_error(format!("{kind} is missing item_id")));
                }
                Ok(Vec::new())
            }
            "response.output_item.added" => self.on_output_item_added(event),
            "response.output_item.done" => self.on_output_item_done(event),
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                if self.event_item_id(event).is_none() {
                    return Err(stream_error(format!("{kind} is missing item_id")));
                }
                Ok(self.on_function_arguments(event, kind))
            }
            "response.custom_tool_call_input.delta" => {
                if self.event_item_id(event).is_none() {
                    return Err(stream_error(format!("{kind} is missing item_id")));
                }
                Ok(self.on_custom_tool_input(event))
            }
            "response.completed" | "response.incomplete" => self.on_response_finish(event, kind),
            "response.failed" => Err(provider_failure(
                &value,
                event,
                "OpenAI Responses response failed",
            )),
            "error" => Err(provider_failure(
                &value,
                event,
                "OpenAI Responses stream error",
            )),
            _ => Ok(Vec::new()),
        }
    }

    fn text_start(&mut self, events: &mut Vec<ProviderEvent>, id: &str, native: Value) {
        if self.open_text.iter().any(|(open_id, _)| open_id == id) {
            return;
        }
        self.started = true;
        self.open_text.push((id.to_string(), native.clone()));
        events.push(ProviderEvent::TextStart {
            native: Some(native),
        });
    }

    fn text_delta(&mut self, events: &mut Vec<ProviderEvent>, id: &str, text: &str, native: Value) {
        if text.is_empty() {
            return;
        }
        self.text_start(events, id, native);
        events.push(ProviderEvent::Text(text.to_string()));
    }

    fn text_end(
        &mut self,
        events: &mut Vec<ProviderEvent>,
        id: &str,
        native: Value,
        text: Option<String>,
    ) {
        let Some(position) = self.open_text.iter().position(|(open_id, _)| open_id == id) else {
            return;
        };
        self.started = true;
        self.open_text.remove(position);
        events.push(ProviderEvent::TextEnd {
            native: Some(native),
            text,
        });
    }

    fn on_output_text(
        &mut self,
        event: &Map<String, Value>,
        kind: &str,
        id: &str,
    ) -> Vec<ProviderEvent> {
        if self.message_id.as_deref() != Some(id) {
            return Vec::new();
        }
        let text = if kind.ends_with(".delta") {
            event.get("delta").and_then(Value::as_str)
        } else {
            event.get("text").and_then(Value::as_str)
        };
        let Some(text) = text.filter(|text| !text.is_empty()) else {
            return Vec::new();
        };
        if kind.ends_with(".done") && self.open_text.iter().any(|(open_id, _)| open_id == id) {
            return Vec::new();
        }
        let native = message_phase_native(id, self.message_phase);
        let mut events = Vec::new();
        self.text_delta(&mut events, id, text, native);
        events
    }

    fn on_refusal_text(&mut self, kind: &str, id: &str, text: &str) -> Vec<ProviderEvent> {
        if self.message_id.as_deref() != Some(id) {
            return Vec::new();
        }
        if !text.is_empty() {
            self.refused = true;
        }
        if text.is_empty() {
            return Vec::new();
        }
        if kind.ends_with(".done") && self.open_text.iter().any(|(open_id, _)| open_id == id) {
            return Vec::new();
        }
        let native = message_phase_native(id, self.message_phase);
        let mut events = Vec::new();
        self.text_delta(&mut events, id, text, native);
        events
    }

    fn on_reasoning_text(
        &mut self,
        event: &Map<String, Value>,
        kind: &str,
    ) -> Result<Vec<ProviderEvent>, ProviderError> {
        let Some(id) = self.event_item_id(event) else {
            return Err(stream_error(format!("{kind} is missing item_id")));
        };
        if !self.reasoning_ids.contains(&id) {
            return Ok(Vec::new());
        }
        let done = kind.ends_with(".done");
        let text = if done {
            event.get("text").and_then(Value::as_str)
        } else {
            event.get("delta").and_then(Value::as_str)
        };
        let Some(text) = text else {
            return Ok(Vec::new());
        };
        if done {
            if !text.is_empty() && !self.reasoning_streamed.contains(&id) {
                self.reasoning_streamed.insert(id);
                self.started = true;
                return Ok(vec![ProviderEvent::Reasoning(text.to_string())]);
            }
            return Ok(Vec::new());
        }
        if text.is_empty() {
            return Ok(Vec::new());
        }
        self.reasoning_streamed.insert(id);
        self.started = true;
        Ok(vec![ProviderEvent::Reasoning(text.to_string())])
    }

    fn reasoning_native(item_id: &str, encrypted: Option<&Value>) -> Value {
        json!({
            "itemId": item_id,
            "reasoningEncryptedContent": encrypted.cloned().unwrap_or(Value::Null),
        })
    }

    fn on_output_item_added(
        &mut self,
        event: &Map<String, Value>,
    ) -> Result<Vec<ProviderEvent>, ProviderError> {
        let Some(item) = event.get("item").and_then(Value::as_object) else {
            return Ok(Vec::new());
        };
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
        let output_index = event.get("output_index").and_then(Value::as_u64);
        let resolved = output_index
            .and_then(|index| self.output_items.get(&index).cloned())
            .or_else(|| item.get("id").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_else(|| self.mint_id("item"));
        if let Some(index) = output_index {
            self.output_items.insert(index, resolved.clone());
        }
        let events = match item_type {
            "message" => {
                let phase = parse_optional_phase(item.get("phase"));
                let mut events = Vec::new();
                let previous: Vec<(String, Value)> = self
                    .open_text
                    .iter()
                    .filter(|(open_id, _)| open_id != &resolved)
                    .cloned()
                    .collect();
                for (previous_id, previous_native) in previous {
                    self.text_end(&mut events, &previous_id, previous_native, None);
                }
                let effective_phase = match phase {
                    Some(phase) => Some(phase),
                    None if self.message_id.as_deref() == Some(resolved.as_str()) => {
                        self.message_phase
                    }
                    None => None,
                };
                self.message_id = Some(resolved);
                self.message_phase = effective_phase;
                events
            }
            "reasoning" => {
                if !self.reasoning_ids.insert(resolved.clone()) {
                    return Ok(Vec::new());
                }
                vec![ProviderEvent::ReasoningStart {
                    native: Some(Self::reasoning_native(
                        &resolved,
                        item.get("encrypted_content"),
                    )),
                }]
            }
            "function_call" | "custom_tool_call" => {
                let Some(call_id) = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                else {
                    return Ok(Vec::new());
                };
                if self.tools.contains_key(&resolved) {
                    return Ok(Vec::new());
                }
                let custom = item_type == "custom_tool_call";
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let raw = if custom {
                    item.get("input").and_then(Value::as_str)
                } else {
                    item.get("arguments").and_then(Value::as_str)
                }
                .unwrap_or_default()
                .to_string();
                let index = self.next_tool_index;
                self.next_tool_index += 1;
                let mut state = ToolState {
                    index,
                    call_id: call_id.to_string(),
                    name: name.clone(),
                    custom,
                    raw: raw.clone(),
                    custom_emitted: false,
                    finalized: false,
                };
                let mut events = Vec::new();
                if custom {
                    if !raw.is_empty() {
                        state.custom_emitted = true;
                        events.push(ProviderEvent::CustomTool {
                            index,
                            id: Some(call_id.to_string()),
                            name: Some(name),
                            input: Some(raw),
                        });
                    }
                } else {
                    events.push(ProviderEvent::ToolCall {
                        index,
                        id: Some(call_id.to_string()),
                        name: Some(name),
                        arguments: None,
                        provider_executed: false,
                    });
                }
                self.tools.insert(resolved, state);
                events
            }
            _ => Vec::new(),
        };
        if !events.is_empty() {
            self.started = true;
        }
        Ok(events)
    }

    fn on_output_item_done(
        &mut self,
        event: &Map<String, Value>,
    ) -> Result<Vec<ProviderEvent>, ProviderError> {
        let Some(item) = event.get("item").and_then(Value::as_object) else {
            return Ok(Vec::new());
        };
        let resolved = self.resolve_item_id(event, item);
        if let Some(index) = event.get("output_index").and_then(Value::as_u64) {
            self.output_items.insert(index, resolved.clone());
        }
        self.finish_item(&resolved, item)
    }

    fn finish_item(
        &mut self,
        resolved: &str,
        item: &Map<String, Value>,
    ) -> Result<Vec<ProviderEvent>, ProviderError> {
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
        if responses_hosted_tool_name(item_type, self.xai).is_some() {
            let events = self.finish_hosted_item(item)?;
            if !events.is_empty() {
                self.started = true;
            }
            return Ok(events);
        }
        let result = match item_type {
            "compaction" => self.finish_compaction(resolved, item),
            "message" => {
                let active = self.message_id.as_deref() == Some(resolved);
                let item_phase = parse_optional_phase(item.get("phase"));
                let phase = match item_phase {
                    Some(phase) => Some(phase),
                    None if active => self.message_phase,
                    None => None,
                };
                let native = message_phase_native(resolved, phase);
                let mut text = String::new();
                let mut refused = false;
                if let Some(parts) = item.get("content").and_then(Value::as_array) {
                    for part in parts {
                        match part.get("type").and_then(Value::as_str) {
                            Some("output_text") => {
                                if let Some(value) = part.get("text").and_then(Value::as_str) {
                                    text.push_str(value);
                                }
                            }
                            Some("refusal") => {
                                if let Some(value) = part.get("refusal").and_then(Value::as_str) {
                                    if !value.is_empty() {
                                        refused = true;
                                    }
                                    text.push_str(value);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if refused {
                    self.refused = true;
                }
                let mut events = Vec::new();
                if !text.is_empty()
                    && !self
                        .open_text
                        .iter()
                        .any(|(open_id, _)| open_id == resolved)
                {
                    self.text_start(&mut events, resolved, native.clone());
                }
                self.text_end(
                    &mut events,
                    resolved,
                    native,
                    (!text.is_empty()).then_some(text),
                );
                if active {
                    self.message_id = None;
                    self.message_phase = None;
                }
                Ok(events)
            }
            "function_call" | "custom_tool_call" => Ok(self.finish_tool_item(resolved, item)),
            "reasoning" => {
                let opened = self.reasoning_ids.remove(resolved);
                let streamed = self.reasoning_streamed.remove(resolved);
                let summary = join_reasoning_parts(item.get("summary"), "summary_text");
                let content = join_reasoning_parts(item.get("content"), "reasoning_text");
                let text = summary.or(content);
                let metadata = Self::reasoning_native(resolved, item.get("encrypted_content"));
                let mut events = Vec::new();
                if !opened {
                    events.push(ProviderEvent::ReasoningStart {
                        native: Some(metadata.clone()),
                    });
                }
                if let Some(text) = text.as_deref().filter(|text| !text.is_empty())
                    && !streamed
                {
                    events.push(ProviderEvent::Reasoning(text.to_string()));
                }
                events.push(ProviderEvent::ReasoningEnd {
                    native: Some(metadata),
                    text,
                });
                Ok(events)
            }
            _ => Ok(Vec::new()),
        };
        if result.as_ref().is_ok_and(|events| !events.is_empty()) {
            self.started = true;
        }
        result
    }

    fn finish_compaction(
        &mut self,
        resolved: &str,
        item: &Map<String, Value>,
    ) -> Result<Vec<ProviderEvent>, ProviderError> {
        let encrypted = item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                compaction_invalid("Compaction output is missing its encrypted content")
            })?;
        if self.completed_compactions.contains(resolved) {
            return Ok(Vec::new());
        }
        self.completed_compactions.insert(resolved.to_string());
        self.started = true;
        Ok(vec![ProviderEvent::Compaction {
            provider: self.provider.clone(),
            id: Some(resolved.to_string()),
            text: None,
            encrypted: Some(encrypted.to_string()),
        }])
    }

    fn finish_hosted_item(
        &mut self,
        item: &Map<String, Value>,
    ) -> Result<Vec<ProviderEvent>, ProviderError> {
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return Ok(Vec::new());
        };
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
        let Some(name) = responses_hosted_tool_name(item_type, self.xai) else {
            return Ok(Vec::new());
        };
        let input = responses_hosted_tool_input(item_type, item);
        let index = self.next_tool_index;
        self.next_tool_index += 1;
        let native = json!({"itemId": id});
        let mut events = vec![
            ProviderEvent::ToolCall {
                index,
                id: Some(id.to_string()),
                name: Some(name.to_string()),
                arguments: Some(js_json(&input)),
                provider_executed: true,
            },
            ProviderEvent::ToolCallMeta {
                index,
                native: native.clone(),
            },
        ];
        let (content, is_error, result_type) = if item_type == "image_generation_call" && !self.xai
        {
            hosted_image_generation_result(item)?
        } else if let Some(error) = item.get("error").filter(|error| !error.is_null()) {
            (error.clone(), true, None)
        } else {
            (Value::Object(item.clone()), false, None)
        };
        events.push(ProviderEvent::ToolResult {
            id: id.to_string(),
            name: name.to_string(),
            content: Box::new(content),
            is_error,
            result_type,
            native: Some(Box::new(native)),
        });
        Ok(events)
    }

    fn finish_tool_item(
        &mut self,
        resolved: &str,
        item: &Map<String, Value>,
    ) -> Vec<ProviderEvent> {
        let custom = item.get("type").and_then(Value::as_str) == Some("custom_tool_call");
        let existing = self.tools.get(resolved).map(|state| {
            (
                state.index,
                state.call_id.clone(),
                state.name.clone(),
                state.raw.clone(),
                state.custom_emitted,
                state.finalized,
            )
        });
        if existing.as_ref().is_some_and(|state| state.5) {
            return Vec::new();
        }
        let call_id = item
            .get("call_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| existing.as_ref().map(|state| state.1.clone()))
            .unwrap_or_default();
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| existing.as_ref().map(|state| state.2.clone()))
            .unwrap_or_default();
        if call_id.is_empty() || name.is_empty() {
            return Vec::new();
        }
        let mut events = Vec::new();
        let (index, raw, custom_emitted) = if let Some((index, _, _, raw, emitted, _)) = existing {
            (index, raw, emitted)
        } else {
            let index = self.next_tool_index;
            self.next_tool_index += 1;
            if !custom {
                events.push(ProviderEvent::ToolCall {
                    index,
                    id: Some(call_id.clone()),
                    name: Some(name.clone()),
                    arguments: None,
                    provider_executed: false,
                });
            }
            (index, String::new(), false)
        };
        self.has_function_call = true;
        if custom {
            let final_input = item
                .get("input")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or(raw);
            if !custom_emitted {
                events.push(ProviderEvent::CustomTool {
                    index,
                    id: Some(call_id.clone()),
                    name: Some(name.clone()),
                    input: Some(final_input.clone()),
                });
            }
            self.tools.insert(
                resolved.to_string(),
                ToolState {
                    index,
                    call_id,
                    name,
                    custom: true,
                    raw: final_input,
                    custom_emitted: true,
                    finalized: true,
                },
            );
        } else {
            let final_arguments = item
                .get("arguments")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or(raw);
            events.push(ProviderEvent::ToolCallFinal {
                index,
                id: Some(call_id.clone()),
                name: Some(name.clone()),
                arguments: final_arguments.clone(),
                header: None,
                provider_executed: false,
            });
            self.tools.insert(
                resolved.to_string(),
                ToolState {
                    index,
                    call_id,
                    name,
                    custom: false,
                    raw: final_arguments,
                    custom_emitted: false,
                    finalized: true,
                },
            );
        }
        events
    }

    fn on_function_arguments(
        &mut self,
        event: &Map<String, Value>,
        kind: &str,
    ) -> Vec<ProviderEvent> {
        let Some(id) = self.event_item_id(event) else {
            return Vec::new();
        };
        let Some(tool) = self.tools.get_mut(&id) else {
            return Vec::new();
        };
        if tool.custom || tool.finalized {
            return Vec::new();
        }
        if kind.ends_with(".done") {
            let Some(final_arguments) = event.get("arguments").and_then(Value::as_str) else {
                return Vec::new();
            };
            if final_arguments == tool.raw {
                return Vec::new();
            }
            if final_arguments.starts_with(&tool.raw) {
                let suffix = final_arguments[tool.raw.len()..].to_string();
                tool.raw.push_str(&suffix);
                if suffix.is_empty() {
                    return Vec::new();
                }
                let index = tool.index;
                self.started = true;
                return vec![ProviderEvent::ToolCall {
                    index,
                    id: None,
                    name: None,
                    arguments: Some(suffix),
                    provider_executed: false,
                }];
            }
            tool.raw = final_arguments.to_string();
            return Vec::new();
        }
        let Some(delta) = event.get("delta").and_then(Value::as_str) else {
            return Vec::new();
        };
        if delta.is_empty() {
            return Vec::new();
        }
        tool.raw.push_str(delta);
        let index = tool.index;
        self.started = true;
        vec![ProviderEvent::ToolCall {
            index,
            id: None,
            name: None,
            arguments: Some(delta.to_string()),
            provider_executed: false,
        }]
    }

    fn on_custom_tool_input(&mut self, event: &Map<String, Value>) -> Vec<ProviderEvent> {
        let Some(id) = self.event_item_id(event) else {
            return Vec::new();
        };
        let Some(delta) = event.get("delta").and_then(Value::as_str) else {
            return Vec::new();
        };
        let Some(tool) = self.tools.get_mut(&id) else {
            return Vec::new();
        };
        if !tool.custom || tool.finalized || delta.is_empty() {
            return Vec::new();
        }
        tool.raw.push_str(delta);
        let first = !tool.custom_emitted;
        tool.custom_emitted = true;
        self.started = true;
        vec![ProviderEvent::CustomTool {
            index: tool.index,
            id: first.then(|| tool.call_id.clone()),
            name: first.then(|| tool.name.clone()),
            input: Some(delta.to_string()),
        }]
    }

    fn on_response_finish(
        &mut self,
        event: &Map<String, Value>,
        kind: &str,
    ) -> Result<Vec<ProviderEvent>, ProviderError> {
        let mut events = Vec::new();
        let response = event.get("response").and_then(Value::as_object);
        if let Some(output) = response
            .and_then(|response| response.get("output"))
            .and_then(Value::as_array)
        {
            for (index, item_value) in output.iter().enumerate() {
                let Some(item) = item_value.as_object() else {
                    continue;
                };
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
                if item_type == "compaction" {
                    let resolved = self
                        .output_items
                        .get(&(index as u64))
                        .cloned()
                        .or_else(|| {
                            item.get("id")
                                .and_then(Value::as_str)
                                .filter(|id| !id.is_empty())
                                .map(str::to_string)
                        })
                        .unwrap_or_else(|| format!("cmp_{}", uuid::Uuid::new_v4().simple()));
                    if !self.completed_compactions.contains(&resolved) {
                        if self.started {
                            return Err(compaction_invalid(
                                "Cannot recover a compaction checkpoint after output has been emitted",
                            ));
                        }
                        events.extend(self.finish_item(&resolved, item)?);
                    }
                    continue;
                }
                if item_type != "function_call" && item_type != "custom_tool_call" {
                    continue;
                }
                let resolved = self
                    .output_items
                    .get(&(index as u64))
                    .cloned()
                    .or_else(|| item.get("id").and_then(Value::as_str).map(str::to_string));
                let Some(resolved) = resolved else {
                    continue;
                };
                let open = self
                    .tools
                    .get(&resolved)
                    .is_some_and(|state| !state.finalized);
                if open {
                    events.extend(self.finish_item(&resolved, item)?);
                }
            }
        }
        let mut open: Vec<(String, usize)> = self
            .tools
            .iter()
            .filter(|(_, state)| !state.finalized)
            .map(|(id, state)| (id.clone(), state.index))
            .collect();
        open.sort_by_key(|(_, index)| *index);
        for (id, _) in open {
            let Some((call_id, name, custom, raw, custom_emitted)) =
                self.tools.get(&id).map(|state| {
                    (
                        state.call_id.clone(),
                        state.name.clone(),
                        state.custom,
                        state.raw.clone(),
                        state.custom_emitted,
                    )
                })
            else {
                continue;
            };
            self.has_function_call = true;
            if custom {
                if !custom_emitted {
                    let index = self.tools[&id].index;
                    events.push(ProviderEvent::CustomTool {
                        index,
                        id: Some(call_id),
                        name: Some(name),
                        input: Some(raw),
                    });
                }
            } else {
                let index = self.tools[&id].index;
                events.push(ProviderEvent::ToolCallFinal {
                    index,
                    id: Some(call_id),
                    name: Some(name),
                    arguments: raw,
                    header: None,
                    provider_executed: false,
                });
            }
            if let Some(state) = self.tools.get_mut(&id) {
                state.finalized = true;
            }
        }
        let mut open_reasoning: Vec<(u64, String)> = self
            .output_items
            .iter()
            .filter(|(_, id)| self.reasoning_ids.contains(*id))
            .map(|(index, id)| (*index, id.clone()))
            .collect();
        open_reasoning.sort_by_key(|(index, _)| *index);
        if open_reasoning.is_empty() {
            let mut fallback: Vec<String> = self.reasoning_ids.iter().cloned().collect();
            fallback.sort();
            for id in fallback {
                self.reasoning_ids.remove(&id);
                self.reasoning_streamed.remove(&id);
                events.push(ProviderEvent::ReasoningEnd {
                    native: None,
                    text: None,
                });
            }
        } else {
            for (_, id) in open_reasoning {
                self.reasoning_ids.remove(&id);
                self.reasoning_streamed.remove(&id);
                events.push(ProviderEvent::ReasoningEnd {
                    native: None,
                    text: None,
                });
            }
        }
        let open_text = std::mem::take(&mut self.open_text);
        for (_, native) in open_text {
            events.push(ProviderEvent::TextEnd {
                native: Some(native),
                text: None,
            });
        }
        if let Some(usage) = response
            .and_then(|response| response.get("usage"))
            .filter(|usage| !usage.is_null())
        {
            events.push(ProviderEvent::Usage(parse_usage(usage)));
        }
        let reason = response
            .and_then(|response| response.get("incomplete_details"))
            .and_then(Value::as_object)
            .and_then(|details| details.get("reason"))
            .and_then(Value::as_str);
        let mut finish = match reason {
            Some("max_output_tokens") => "max_output_tokens".to_string(),
            Some("content_filter") => "content_filter".to_string(),
            Some("reasoning_deadline_exceeded") => {
                if self.has_function_call {
                    "tool-calls".to_string()
                } else {
                    "stop".to_string()
                }
            }
            Some(other) => {
                if self.has_function_call {
                    "tool-calls".to_string()
                } else {
                    other.to_string()
                }
            }
            None => {
                if self.has_function_call {
                    "tool-calls".to_string()
                } else if kind == "response.incomplete" {
                    "unknown".to_string()
                } else {
                    "stop".to_string()
                }
            }
        };
        if self.refused && finish == "stop" {
            finish = "refusal".to_string();
        }
        events.push(ProviderEvent::Done {
            finish_reason: Some(finish),
        });
        Ok(events)
    }
}

fn join_reasoning_parts(value: Option<&Value>, part_type: &str) -> Option<String> {
    let parts = value?.as_array()?;
    let texts: Vec<&str> = parts
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some(part_type))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect();
    if texts.iter().all(|text| text.is_empty()) {
        return None;
    }
    Some(texts.join("\n\n"))
}

fn parse_usage(usage: &Value) -> Usage {
    let input_tokens = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached_tokens = usage
        .pointer("/input_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_write_tokens = usage
        .pointer("/input_tokens_details/cache_write_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning_tokens = usage
        .pointer("/output_tokens_details/reasoning_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let provider_cost = crate::usage_provider_cost(usage);
    Usage {
        context_tokens: None,
        input_tokens,
        cached_tokens,
        cache_write_tokens,
        output_tokens,
        reasoning_tokens,
        total_tokens: usage
            .get("total_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(input_tokens.saturating_add(output_tokens)),
        cost: provider_cost.unwrap_or(0.0),
        cost_from_provider: provider_cost.is_some(),
        cache_ttl: crate::usage_cache_ttl(usage),
    }
}

fn as_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn error_detail(event: &Map<String, Value>) -> (Option<String>, Option<String>) {
    let raw = event.get("error").or_else(|| {
        event
            .get("response")
            .and_then(Value::as_object)
            .and_then(|response| response.get("error"))
    });
    let nested = raw.and_then(Value::as_object);
    let nested_message = raw.and_then(Value::as_str).map(str::to_string).or_else(|| {
        nested
            .and_then(|object| object.get("message"))
            .and_then(as_text)
    });
    let message = event.get("message").and_then(as_text).or(nested_message);
    let code = event.get("code").and_then(as_text).or_else(|| {
        nested
            .and_then(|object| object.get("code"))
            .and_then(as_text)
    });
    (message, code)
}

fn provider_failure(value: &Value, event: &Map<String, Value>, fallback: &str) -> ProviderError {
    let (message, code) = error_detail(event);
    let summary = match (code, message) {
        (Some(code), Some(message)) => Some(format!("{code}: {message}")),
        (None, Some(message)) => Some(message),
        (Some(code), None) => Some(code),
        (None, None) => None,
    };
    let body = js_json(value);
    let message = summary.unwrap_or_else(|| {
        if body == "{}" {
            fallback.to_string()
        } else {
            body
        }
    });
    ProviderError::Stream {
        message,
        retry_after: crate::RetryAfter::from_value(value),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use futures_util::StreamExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::{Provider, ProviderProtocol, ProviderSession, ToolCall};

    fn test_config(mode: &str, model: &str) -> ProviderConfig {
        ProviderConfig {
            mode: mode.to_string(),
            base_url: "https://example.test/v1".to_string(),
            api_key: "test-key".to_string(),
            model: model.to_string(),
        }
    }

    fn read_tool() -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "read",
                "description": "Read a file",
                "parameters": {
                    "type": "object",
                    "properties": {"file_path": {"type": "string"}},
                    "required": ["file_path"],
                },
            },
        })
    }

    fn patch_tool() -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "patch",
                "description": "Apply a unified patch.",
                "parameters": {
                    "type": "object",
                    "properties": {"patchText": {"type": "string"}},
                    "required": ["patchText"],
                },
            },
        })
    }

    #[test]
    fn lowers_messages_tools_and_generation_options() {
        let config = test_config("openai", "gpt-5");
        let messages = vec![
            ChatMessage::system("Base system."),
            ChatMessage::user("Hello"),
            ChatMessage::assistant_tool_calls(
                Some("Checking".to_string()),
                vec![ToolCall::function(
                    "call.1",
                    "read",
                    r#"{"file_path": "a.txt"}"#,
                )],
            ),
            ChatMessage::tool("call.1", "file contents"),
            ChatMessage::system("Late update"),
            ChatMessage::user("Next"),
        ];
        let (tools, customs) = lower_tools(&[read_tool()], &[]);
        assert!(customs.is_empty());
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &tools,
            customs: &customs,
            temperature: 0.2,
            effort: Some("high"),
            verbosity: Some("low"),
            max_output_tokens: Some(1024),
            cache: CacheSetting::None,
            affinity: None,
            native: None,
        })
        .unwrap();
        assert_eq!(
            body,
            json!({
                "model": "gpt-5",
                "input": [
                    {"type": "message", "role": "developer", "content": "Base system."},
                    {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Hello"}]},
                    {"type": "message", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "Checking"}]},
                    {"type": "function_call", "call_id": "call.1", "name": "read", "arguments": "{\"file_path\":\"a.txt\"}", "status": "completed"},
                    {"type": "function_call_output", "call_id": "call.1", "output": "file contents"},
                    {"type": "message", "role": "developer", "content": "Late update"},
                    {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Next"}]},
                ],
                "store": false,
                "include": ["reasoning.encrypted_content"],
                "stream": true,
                "max_output_tokens": 1024,
                "temperature": 0.2,
                "reasoning": {"effort": "high"},
                "text": {"verbosity": "low"},
                "tools": [{
                    "type": "function",
                    "name": "read",
                    "description": "Read a file",
                    "parameters": {
                        "type": "object",
                        "properties": {"file_path": {"type": "string"}},
                        "required": ["file_path"],
                    },
                    "strict": false,
                }],
            })
        );
    }

    #[test]
    fn lowers_images_to_responses_input_content() {
        let config = test_config("openai", "gpt-5");
        let messages = vec![ChatMessage::user_with_images(
            "look",
            vec![
                crate::ImagePart {
                    url: "data:image/png;base64,AAAA".to_string(),
                    note: "screen".to_string(),
                    mime_type: None,
                    native: None,
                },
                crate::ImagePart {
                    url: "https://example.test/x.png".to_string(),
                    note: String::new(),
                    mime_type: Some("image/png".to_string()),
                    native: None,
                },
            ],
        )];
        let customs = HashMap::new();
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            customs: &customs,
            temperature: 0.0,
            effort: None,
            verbosity: None,
            max_output_tokens: None,
            cache: CacheSetting::None,
            affinity: None,
            native: None,
        })
        .unwrap();
        assert_eq!(
            body["input"],
            json!([{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "look\n- screen"},
                    {"type": "input_image", "image_url": "data:image/png;base64,AAAA", "detail": "auto"},
                    {"type": "input_image", "image_url": "https://example.test/x.png", "detail": "auto"},
                ],
            }])
        );
        assert!(body.get("max_output_tokens").is_none());
        assert!(body.get("reasoning").is_none());
        assert!(body.get("text").is_none());
    }

    #[test]
    fn custom_tools_flatten_grammar_and_replay_raw_inputs() {
        let config = test_config("openai", "gpt-5");
        let (tools, customs) = lower_tools(&[patch_tool()], &["lark".to_string()]);
        assert_eq!(tools[0]["type"], json!("custom"));
        assert_eq!(tools[0]["name"], json!("patch"));
        assert_eq!(tools[0]["format"]["type"], json!("grammar"));
        assert_eq!(tools[0]["format"]["syntax"], json!("lark"));
        assert_eq!(
            tools[0]["format"]["definition"],
            json!(crate::patch_grammar())
        );
        assert!(customs.contains_key("patch"));
        let messages = vec![
            ChatMessage::assistant_tool_calls(
                None,
                vec![ToolCall::function(
                    "call.1",
                    "patch",
                    r#"{"patchText":"*** Begin Patch\n*** End Patch"}"#,
                )],
            ),
            ChatMessage::tool("call.1", "ok"),
        ];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &tools,
            customs: &customs,
            temperature: 0.2,
            effort: None,
            verbosity: None,
            max_output_tokens: None,
            cache: CacheSetting::None,
            affinity: None,
            native: None,
        })
        .unwrap();
        assert_eq!(
            body["input"],
            json!([
                {
                    "type": "custom_tool_call",
                    "call_id": "call.1",
                    "name": "patch",
                    "input": "*** Begin Patch\n*** End Patch",
                    "status": "completed",
                },
                {
                    "type": "custom_tool_call_output",
                    "call_id": "call.1",
                    "output": "ok",
                },
            ])
        );
    }

    #[test]
    fn stream_parser_maps_errors_and_incomplete_finish() {
        let mut parser = ResponsesStreamParser::default();
        let error = parser
            .parse_event(
                r#"{"type":"error","error":{"code":"rate_limit_exceeded","message":"Slow down"},"retry_after_ms":500}"#,
            )
            .unwrap_err();
        match error {
            ProviderError::Stream {
                message,
                retry_after,
            } => {
                assert_eq!(message, "rate_limit_exceeded: Slow down");
                assert!(retry_after.is_some());
            }
            other => panic!("unexpected error: {other:?}"),
        }
        let missing = parser
            .parse_event(r#"{"type":"response.output_text.delta","delta":"x"}"#)
            .unwrap_err();
        assert!(
            matches!(missing, ProviderError::Stream { ref message, .. } if message == "response.output_text.delta is missing item_id"),
            "{missing}"
        );
        let events = parser
            .parse_event(
                r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":10,"output_tokens":5,"output_tokens_details":{"reasoning_tokens":2}}}}"#,
            )
            .unwrap();
        assert!(matches!(
            &events[0],
            ProviderEvent::Usage(usage)
                if usage.input_tokens == 10 && usage.output_tokens == 5 && usage.reasoning_tokens == 2
        ));
        assert!(matches!(
            &events[1],
            ProviderEvent::Done { finish_reason: Some(reason) } if reason == "max_output_tokens"
        ));
        assert!(!accepts_sse_frame("message", "[DONE]"));
        assert!(!accepts_sse_frame("message", "null"));
        assert!(!accepts_sse_frame("message", ""));
        assert!(accepts_sse_frame("response.completed", "{}"));
    }

    #[tokio::test]
    async fn responses_http_request_and_stream_events_match_upstream() {
        let sse = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[]}}\n\n",
            "event: response.reasoning_summary_text.delta\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"item_id\":\"rs_1\",\"output_index\":0,\"summary_index\":0,\"delta\":\"think\"}\n\n",
            "event: response.reasoning_summary_text.done\n",
            "data: {\"type\":\"response.reasoning_summary_text.done\",\"item_id\":\"rs_1\",\"output_index\":0,\"summary_index\":0,\"text\":\"think\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"think\"}],\"encrypted_content\":null}}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"status\":\"in_progress\",\"content\":[]}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"output_index\":1,\"content_index\":0,\"delta\":\"Hi\"}\n\n",
            "event: response.output_text.done\n",
            "data: {\"type\":\"response.output_text.done\",\"item_id\":\"msg_1\",\"output_index\":1,\"content_index\":0,\"text\":\"Hi\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hi\"}]}}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":2,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_abc\",\"name\":\"read\",\"arguments\":\"\"}}\n\n",
            "event: response.function_call_arguments.delta\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"output_index\":2,\"delta\":\"{\\\"file_path\\\":\"}\n\n",
            "event: response.function_call_arguments.delta\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_wrong\",\"output_index\":2,\"delta\":\"\\\"a.txt\\\"}\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":2,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_abc\",\"name\":\"read\",\"arguments\":\"{\\\"file_path\\\":\\\"a.txt\\\"}\"}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"usage\":{\"input_tokens\":12,\"input_tokens_details\":{\"cached_tokens\":4},\"output_tokens\":5,\"output_tokens_details\":{\"reasoning_tokens\":2},\"total_tokens\":17}}}\n\n",
        );
        type Captured = (String, String, Vec<(String, String)>, Value);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let captured: Arc<Mutex<Captured>> = Arc::new(Mutex::new((
            String::new(),
            String::new(),
            Vec::new(),
            Value::Null,
        )));
        let seen = captured.clone();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 4096];
            let separator = [13u8, 10u8, 13, 10];
            loop {
                let read = socket.read(&mut chunk).await.unwrap();
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
                let Some(position) = buffer
                    .windows(separator.len())
                    .position(|window| window == separator)
                else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buffer[..position]).to_string();
                let mut lines = head.lines();
                let request_line = lines.next().unwrap_or_default().to_string();
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or_default().to_string();
                let headers: Vec<(String, String)> = lines
                    .filter_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        Some((name.trim().to_ascii_lowercase(), value.trim().to_string()))
                    })
                    .collect();
                let length = headers
                    .iter()
                    .find(|(name, _)| name == "content-length")
                    .and_then(|(_, value)| value.parse::<usize>().ok())
                    .unwrap_or(0);
                if buffer.len() < position + separator.len() + length {
                    continue;
                }
                let body = &buffer[position + separator.len()..position + separator.len() + length];
                *seen.lock().unwrap() =
                    (method, path, headers, serde_json::from_slice(body).unwrap());
                break;
            }
            let mut response = Vec::new();
            response.extend_from_slice(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n");
            response.extend_from_slice(format!("Content-Length: {}\r\n\r\n", sse.len()).as_bytes());
            response.extend_from_slice(sse.as_bytes());
            let _ = socket.write_all(&response).await;
        });

        let provider = Provider::new(ProviderConfig {
            mode: "openai".to_string(),
            base_url: format!("http://{address}/v1"),
            api_key: "test-key".to_string(),
            model: "gpt-5".to_string(),
        })
        .unwrap()
        .with_protocol(ProviderProtocol::OpenAiResponses);
        let tools = vec![read_tool()];
        let native = json!({"serviceTier": "priority"});
        let session = ProviderSession {
            session_id: "session-1",
            affinity: "affinity-1",
            reasoning_effort: Some("high"),
            max_tokens: None,
            text_verbosity: Some("low"),
            native: Some(&native),
            cache_ttl: None,
        };
        let mut stream = provider
            .stream_chat_for_session(
                &[ChatMessage::system("Base."), ChatMessage::user("Hi")],
                &tools,
                0.2,
                session,
            )
            .await
            .unwrap();
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            events.push(event.unwrap());
        }

        let (method, path, headers, body) = captured.lock().unwrap().clone();
        assert_eq!(method, "POST");
        assert_eq!(path, "/v1/responses");
        let header = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(header("authorization"), Some("Bearer test-key"));
        assert_eq!(header("x-api-key"), None);
        assert_eq!(header("anthropic-version"), None);
        assert_eq!(body["model"], json!("gpt-5"));
        assert_eq!(body["store"], json!(false));
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["temperature"], json!(0.2));
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
        assert_eq!(body["text"], json!({"verbosity": "low"}));
        assert_eq!(body["prompt_cache_key"], json!("affinity-1"));
        assert_eq!(body["service_tier"], json!("priority"));
        assert!(body.get("prompt_cache_options").is_none());
        assert!(body.get("prompt_cache_retention").is_none());
        assert!(body.get("max_output_tokens").is_none());
        assert_eq!(
            body["input"][0],
            json!({"type": "message", "role": "developer", "content": "Base."})
        );
        assert_eq!(
            body["input"][1],
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Hi"}]})
        );
        assert_eq!(body["tools"][0]["type"], json!("function"));
        assert_eq!(body["tools"][0]["name"], json!("read"));
        assert_eq!(body["tools"][0]["strict"], json!(false));
        assert_eq!(body["tools"][0]["parameters"]["required"], json!(["path"]));

        assert!(matches!(
            &events[0],
            ProviderEvent::ReasoningStart { native: Some(native) }
                if native == &json!({"itemId": "rs_1", "reasoningEncryptedContent": null})
        ));
        assert!(matches!(&events[1], ProviderEvent::Reasoning(text) if text == "think"));
        assert!(matches!(
            &events[2],
            ProviderEvent::ReasoningEnd { native: Some(native), text: Some(text) }
                if native == &json!({"itemId": "rs_1", "reasoningEncryptedContent": null})
                    && text == "think"
        ));
        assert!(matches!(
            &events[3],
            ProviderEvent::TextStart { native: Some(native) }
                if native == &json!({"itemId": "msg_1"})
        ));
        assert!(matches!(&events[4], ProviderEvent::Text(text) if text == "Hi"));
        assert!(matches!(
            &events[5],
            ProviderEvent::TextEnd { native: Some(native), text: Some(text) }
                if native == &json!({"itemId": "msg_1"}) && text == "Hi"
        ));
        assert!(matches!(
            &events[6],
            ProviderEvent::ToolCall {
                index: 0,
                id: Some(id),
                name: Some(name),
                arguments: None,
                provider_executed: false,
            } if id == "call_abc" && name == "read"
        ));
        assert!(matches!(
            &events[7],
            ProviderEvent::ToolCall { index: 0, id: None, name: None, arguments: Some(text) , provider_executed: false}
                if text == "{\"file_path\":"
        ));
        assert!(matches!(
            &events[8],
            ProviderEvent::ToolCall { index: 0, id: None, name: None, arguments: Some(text) , provider_executed: false}
                if text == "\"a.txt\"}"
        ));
        assert!(matches!(
            &events[9],
            ProviderEvent::ToolCallFinal { index: 0, id: Some(id), name: Some(name), arguments, header: None , provider_executed: false}
                if id == "call_abc" && name == "read" && arguments == "{\"file_path\":\"a.txt\"}"
        ));
        assert!(matches!(
            &events[10],
            ProviderEvent::Usage(usage)
                if usage.input_tokens == 12
                    && usage.cached_tokens == 4
                    && usage.output_tokens == 5
                    && usage.reasoning_tokens == 2
                    && usage.total_tokens == 17
        ));
        assert!(matches!(
            &events[11],
            ProviderEvent::Done { finish_reason: Some(reason) } if reason == "tool-calls"
        ));
        assert_eq!(events.len(), 12);
    }

    #[tokio::test]
    async fn custom_tool_events_wrap_through_freeform_stream() {
        let (_, customs) = lower_tools(&[patch_tool()], &["lark".to_string()]);
        let mut parser = ResponsesStreamParser::default();
        let mut raw_events: Vec<Result<ProviderEvent, ProviderError>> = Vec::new();
        for data in [
            r#"{"type":"response.output_item.added","output_index":0,"item":{"id":"ctc_1","type":"custom_tool_call","call_id":"call_1","name":"patch","input":""}}"#,
            r#"{"type":"response.custom_tool_call_input.delta","item_id":"ctc_1","output_index":0,"delta":"*** Begin Patch\n*** End Patch"}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"id":"ctc_1","type":"custom_tool_call","call_id":"call_1","name":"patch","input":"*** Begin Patch\n*** End Patch"}}"#,
            r#"{"type":"response.completed","response":{"id":"resp_1"}}"#,
        ] {
            raw_events.extend(parser.parse_event(data).unwrap().into_iter().map(Ok));
        }
        let mut stream =
            crate::freeform_stream(Box::pin(futures_util::stream::iter(raw_events)), customs);
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            events.push(event.unwrap());
        }
        let final_call = events
            .iter()
            .find_map(|event| match event {
                ProviderEvent::ToolCallFinal {
                    id,
                    name,
                    arguments,
                    ..
                } => Some((id.clone(), name.clone(), arguments.clone())),
                _ => None,
            })
            .expect("freeform ToolCallFinal");
        assert_eq!(final_call.0.as_deref(), Some("call_1"));
        assert_eq!(final_call.1.as_deref(), Some("patch"));
        assert_eq!(
            final_call.2,
            js_json(&json!({"patchText": "*** Begin Patch\n*** End Patch"}))
        );
        assert!(matches!(
            events.last(),
            Some(ProviderEvent::Done { finish_reason: Some(reason) }) if reason == "tool-calls"
        ));
    }
    #[test]
    fn replays_encrypted_reasoning_items_and_merges_duplicate_ids() {
        let config = test_config("openai", "gpt-5");
        let messages = vec![
            ChatMessage::user("hi"),
            ChatMessage::assistant_tool_calls(
                None,
                vec![ToolCall::function("call.1", "read", "{}")],
            )
            .with_reasoning(vec![
                crate::ReasoningPart::new("plan")
                    .with_native(json!({
                        "itemId": "rs_1",
                        "reasoningEncryptedContent": "state",
                    }))
                    .with_scope("openai", "gpt-5", "openai"),
                crate::ReasoningPart::new("")
                    .with_native(json!({
                        "itemId": "rs_2",
                        "reasoningEncryptedContent": "opaque",
                    }))
                    .with_scope("openai", "gpt-5", "openai"),
                crate::ReasoningPart::new("more")
                    .with_native(json!({
                        "itemId": "rs_1",
                        "reasoningEncryptedContent": "state-2",
                    }))
                    .with_scope("openai", "gpt-5", "openai"),
                crate::ReasoningPart::new("wrong route")
                    .with_native(json!({
                        "itemId": "rs_3",
                        "reasoningEncryptedContent": "other",
                    }))
                    .with_scope("anthropic", "claude-opus-5", "openai"),
                crate::ReasoningPart::new("plain"),
            ]),
        ];
        let customs = HashMap::new();
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            customs: &customs,
            temperature: 0.0,
            effort: None,
            verbosity: None,
            max_output_tokens: None,
            cache: CacheSetting::None,
            affinity: None,
            native: None,
        })
        .unwrap();
        assert_eq!(
            body["input"],
            json!([
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {
                    "type": "reasoning",
                    "id": "rs_1",
                    "summary": [
                        {"type": "summary_text", "text": "plan"},
                        {"type": "summary_text", "text": "more"},
                    ],
                    "encrypted_content": "state-2",
                },
                {
                    "type": "reasoning",
                    "id": "rs_2",
                    "summary": [],
                    "encrypted_content": "opaque",
                },
                {"type": "function_call", "call_id": "call.1", "name": "read", "arguments": "{}", "status": "completed"},
            ])
        );
    }

    #[test]
    fn stream_parser_preserves_encrypted_reasoning_and_done_only_items() {
        let mut parser = ResponsesStreamParser::default();
        let mut events = Vec::new();
        for frame in [
            r#"{"type":"response.output_item.added","output_index":0,"item":{"id":"rs_1","type":"reasoning"}}"#,
            r#"{"type":"response.reasoning_summary_text.delta","item_id":"rs_1","output_index":0,"summary_index":0,"delta":"think"}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"id":"rs_1","type":"reasoning","summary":[{"type":"summary_text","text":"think"}],"encrypted_content":"encrypted-state"}}"#,
            r#"{"type":"response.output_item.done","output_index":1,"item":{"id":"rs_2","type":"reasoning","encrypted_content":"opaque"}}"#,
        ] {
            events.extend(parser.parse_event(frame).unwrap());
        }
        assert_eq!(
            events,
            vec![
                ProviderEvent::ReasoningStart {
                    native: Some(json!({"itemId": "rs_1", "reasoningEncryptedContent": null}))
                },
                ProviderEvent::Reasoning("think".to_string()),
                ProviderEvent::ReasoningEnd {
                    native: Some(
                        json!({"itemId": "rs_1", "reasoningEncryptedContent": "encrypted-state"})
                    ),
                    text: Some("think".to_string()),
                },
                ProviderEvent::ReasoningStart {
                    native: Some(json!({"itemId": "rs_2", "reasoningEncryptedContent": "opaque"}))
                },
                ProviderEvent::ReasoningEnd {
                    native: Some(json!({"itemId": "rs_2", "reasoningEncryptedContent": "opaque"})),
                    text: None,
                },
            ]
        );
    }

    #[test]
    fn stream_parser_closes_open_reasoning_on_response_completion() {
        let mut parser = ResponsesStreamParser::default();
        let mut events = parser
            .parse_event(
                r#"{"type":"response.output_item.added","output_index":0,"item":{"id":"rs_1","type":"reasoning"}}"#,
            )
            .unwrap();
        events.extend(
            parser
                .parse_event(
                    r#"{"type":"response.reasoning_summary_text.delta","item_id":"rs_1","output_index":0,"summary_index":0,"delta":"think"}"#,
                )
                .unwrap(),
        );
        events.extend(
            parser
                .parse_event(r#"{"type":"response.completed","response":{"id":"resp_1"}}"#)
                .unwrap(),
        );
        assert!(matches!(
            &events[2],
            ProviderEvent::ReasoningEnd {
                native: None,
                text: None
            }
        ));
        assert!(matches!(
            &events[3],
            ProviderEvent::Done { finish_reason: Some(reason) } if reason == "stop"
        ));
    }

    fn cache_body(cache: CacheSetting, affinity: Option<&str>) -> Result<Value, ProviderError> {
        let config = test_config("openai", "gpt-5.6");
        let customs = HashMap::new();
        build_body(&RequestBody {
            config: &config,
            messages: &[ChatMessage::user("hi")],
            tools: &[],
            customs: &customs,
            temperature: 0.0,
            effort: None,
            verbosity: None,
            max_output_tokens: None,
            cache,
            affinity,
            native: None,
        })
    }

    #[test]
    fn sends_prompt_cache_key_and_request_ttl_like_upstream() {
        let keyed = cache_body(CacheSetting::Auto, Some("session_123")).unwrap();
        assert_eq!(keyed["prompt_cache_key"], json!("session_123"));
        assert!(keyed.get("prompt_cache_options").is_none());
        assert!(keyed.get("prompt_cache_retention").is_none());

        let options = cache_body(CacheSetting::from_ttl(Some("30m")), Some("session_123")).unwrap();
        assert_eq!(options["prompt_cache_options"], json!({"ttl": "30m"}));
        assert!(options.get("prompt_cache_retention").is_none());

        let retention =
            cache_body(CacheSetting::from_ttl(Some("24h")), Some("session_123")).unwrap();
        assert_eq!(retention["prompt_cache_retention"], json!("24h"));
        assert!(retention.get("prompt_cache_options").is_none());

        let unset = cache_body(CacheSetting::Auto, None).unwrap();
        assert!(unset.get("prompt_cache_key").is_none());
        assert!(unset.get("prompt_cache_options").is_none());
        assert!(unset.get("prompt_cache_retention").is_none());

        let disabled = cache_body(CacheSetting::None, Some("session_123")).unwrap();
        assert!(disabled.get("prompt_cache_key").is_none());

        let long = "é".repeat(70);
        let clamped = cache_body(CacheSetting::Auto, Some(&long)).unwrap();
        assert_eq!(
            clamped["prompt_cache_key"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            64
        );

        let error = cache_body(
            CacheSetting::from_ttl(Some("future-ttl")),
            Some("session_123"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("cache.ttl"), "{error}");
    }

    fn native_body(
        native: Option<&Value>,
        effort: Option<&str>,
        verbosity: Option<&str>,
    ) -> Result<Value, ProviderError> {
        let config = test_config("openai", "gpt-5.6");
        let specs = vec![
            read_tool(),
            json!({
                "type": "function",
                "function": {
                    "name": "grep",
                    "description": "Search files",
                    "parameters": {"type": "object"},
                },
            }),
        ];
        let (tools, customs) = lower_tools(&specs, &[]);
        build_body(&RequestBody {
            config: &config,
            messages: &[ChatMessage::user("think")],
            tools: &tools,
            customs: &customs,
            temperature: 0.0,
            effort,
            verbosity,
            max_output_tokens: None,
            cache: CacheSetting::Auto,
            affinity: Some("session_123"),
            native,
        })
    }

    #[test]
    fn maps_openai_provider_options_to_responses_options() {
        let native = json!({
            "reasoningEffort": "high",
            "reasoningSummary": "auto",
            "include": ["reasoning.encrypted_content"],
            "metadata": {"environment": "test", "tenant": "acme"},
            "safetyIdentifier": "user_123",
            "streamOptions": {"includeObfuscation": false},
            "topLogprobs": 5,
            "truncation": "disabled",
            "serviceTier": "priority",
            "allowedTools": {"toolNames": ["read", "grep"], "mode": "required"},
            "maxToolCalls": 4,
            "parallelToolCalls": false
        });
        let body = native_body(Some(&native), None, None).unwrap();
        assert_eq!(body["store"], json!(false));
        assert_eq!(body["prompt_cache_key"], json!("session_123"));
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(
            body["reasoning"],
            json!({"effort": "high", "summary": "auto"})
        );
        assert!(body.get("text").is_none());
        assert_eq!(
            body["metadata"],
            json!({"environment": "test", "tenant": "acme"})
        );
        assert_eq!(body["safety_identifier"], json!("user_123"));
        assert_eq!(
            body["stream_options"],
            json!({"include_obfuscation": false})
        );
        assert_eq!(body["top_logprobs"], json!(5));
        assert_eq!(body["truncation"], json!("disabled"));
        assert_eq!(body["service_tier"], json!("priority"));
        assert_eq!(
            body["tool_choice"],
            json!({
                "type": "allowed_tools",
                "mode": "required",
                "tools": [
                    {"type": "function", "name": "read"},
                    {"type": "function", "name": "grep"},
                ],
            })
        );
        assert_eq!(body["max_tool_calls"], json!(4));
        assert_eq!(body["parallel_tool_calls"], json!(false));
    }

    #[test]
    fn drops_malformed_native_options_individually() {
        let native = json!({
            "topLogprobs": 25,
            "metadata": {"tenant": 7},
            "reasoningEffort": "high",
            "serviceTier": "priority",
            "maxToolCalls": 4,
            "streamOptions": {"includeObfuscation": "yes"},
            "truncation": "sometimes",
            "allowedTools": {"toolNames": "read"},
            "parallelToolCalls": "yes",
            "reasoningSummary": "detailed-ish"
        });
        let body = native_body(Some(&native), None, None).unwrap();
        assert!(body.get("top_logprobs").is_none());
        assert!(body.get("metadata").is_none());
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
        assert_eq!(body["service_tier"], json!("priority"));
        assert_eq!(body["max_tool_calls"], json!(4));
        assert!(body.get("stream_options").is_none());
        assert!(body.get("truncation").is_none());
        assert!(body.get("tool_choice").is_none());
        assert!(body.get("parallel_tool_calls").is_none());
    }

    #[test]
    fn passes_through_custom_reasoning_effort_verbosity_tier_and_mode() {
        let native = json!({
            "reasoningEffort": "experimental",
            "reasoningMode": "pro",
            "reasoningContext": "current_turn",
            "textVerbosity": "verbose",
            "serviceTier": "future-tier",
            "store": true
        });
        let body = native_body(Some(&native), Some("low"), Some("medium")).unwrap();
        assert_eq!(
            body["reasoning"],
            json!({
                "effort": "experimental",
                "mode": "pro",
                "context": "current_turn",
            })
        );
        assert_eq!(body["text"], json!({"verbosity": "verbose"}));
        assert_eq!(body["service_tier"], json!("future-tier"));
        assert_eq!(body["store"], json!(true));
        assert!(body.get("reasoningMode").is_none());
        assert!(body.get("reasoningContext").is_none());

        let fallback = native_body(None, Some("high"), Some("low")).unwrap();
        assert_eq!(fallback["reasoning"], json!({"effort": "high"}));
        assert_eq!(fallback["text"], json!({"verbosity": "low"}));
        assert_eq!(fallback["store"], json!(false));
    }

    #[test]
    fn include_defaults_empty_override_and_custom_includables() {
        let default = native_body(None, None, None).unwrap();
        assert_eq!(default["include"], json!(["reasoning.encrypted_content"]));

        let empty = native_body(Some(&json!({"include": []})), None, None).unwrap();
        assert!(empty.get("include").is_none());

        let custom = native_body(
            Some(&json!({"include": [
                "code_interpreter_call.outputs",
                "bogus.thing"
            ]})),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            custom["include"],
            json!(["code_interpreter_call.outputs", "bogus.thing"])
        );
    }

    #[test]
    fn lowers_context_management_and_rejects_malformed_entries() {
        let native = json!({
            "contextManagement": [
                {"type": "compaction", "compactThreshold": 100000},
                {"type": "compaction"}
            ]
        });
        let body = native_body(Some(&native), None, None).unwrap();
        assert_eq!(
            body["context_management"],
            json!([
                {"type": "compaction", "compact_threshold": 100000},
                {"type": "compaction"}
            ])
        );

        let error = native_body(
            Some(&json!({"contextManagement": [{"type": "compaction", "compactThreshold": 0}]})),
            None,
            None,
        )
        .unwrap_err();
        assert!(error.to_string().contains("compactThreshold"), "{error}");
        let error =
            native_body(Some(&json!({"contextManagement": "bad"})), None, None).unwrap_err();
        assert!(error.to_string().contains("contextManagement"), "{error}");
    }

    #[test]
    fn persistent_reasoning_omits_effort_and_adds_clock_tool() {
        let native = json!({
            "reasoningEffort": "high",
            "reasoningSummary": "auto",
            "truncation": "disabled",
            "experimental": {"persistentReasoning": {"deadline": "24h"}}
        });
        let body = native_body(Some(&native), Some("low"), None).unwrap();
        assert_eq!(
            body["reasoning"],
            json!({
                "summary": "auto",
                "experimental": {"persistent": {"deadline": "24h"}},
            })
        );
        assert!(body.get("experimental").is_none());
        assert_eq!(body["truncation"], json!("disabled"));
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.last().unwrap(), &json!({"type": "clock"}));
        assert_eq!(tools.len(), 3);

        let error = native_body(
            Some(&json!({
                "truncation": "auto",
                "experimental": {"persistentReasoning": {"deadline": "24h"}}
            })),
            None,
            None,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("persistent reasoning requires truncation: \"disabled\""),
            "{error}"
        );
    }

    #[test]
    fn lowers_generation_options_and_tool_choice_from_native() {
        let native = json!({
            "topP": 0.8,
            "frequencyPenalty": -0.25,
            "presencePenalty": 0.25,
            "toolChoice": "none",
        });
        let body = native_body(Some(&native), None, None).unwrap();
        assert_eq!(body["top_p"], json!(0.8));
        assert_eq!(body["frequency_penalty"], json!(-0.25));
        assert_eq!(body["presence_penalty"], json!(0.25));
        assert_eq!(body["tool_choice"], json!("none"));

        for (choice, expected) in [
            (json!("auto"), json!("auto")),
            (json!("required"), json!("required")),
            (
                json!({"type": "tool", "name": "read"}),
                json!({"type": "function", "name": "read"}),
            ),
        ] {
            let body = native_body(Some(&json!({"toolChoice": choice})), None, None).unwrap();
            assert_eq!(body["tool_choice"], expected, "{choice}");
        }
        let no_tools = build_body(&RequestBody {
            config: &test_config("openai", "gpt-5.6"),
            messages: &[ChatMessage::user("hi")],
            tools: &[],
            customs: &HashMap::new(),
            temperature: 0.0,
            effort: None,
            verbosity: None,
            max_output_tokens: None,
            cache: CacheSetting::None,
            affinity: None,
            native: Some(&json!({"toolChoice": "required"})),
        })
        .unwrap();
        assert!(no_tools.get("tool_choice").is_none());
        assert!(
            native_body(
                Some(&json!({"toolChoice": {"type": "sometimes"}})),
                None,
                None
            )
            .is_err()
        );
    }

    #[test]
    fn stream_parser_decodes_hosted_tool_items_and_image_results() {
        let item = json!({
            "type": "web_search_call",
            "id": "ws_1",
            "status": "completed",
            "action": {"type": "search", "query": "effect 4"},
        });
        let mut parser = ResponsesStreamParser::default();
        let events = parser
            .parse_event(&json!({"type": "response.output_item.done", "item": item}).to_string())
            .unwrap();
        assert_eq!(events.len(), 3);
        match &events[0] {
            ProviderEvent::ToolCall {
                index: 0,
                id: Some(id),
                name: Some(name),
                arguments: Some(arguments),
                provider_executed: true,
            } => {
                assert_eq!(id, "ws_1");
                assert_eq!(name, "web_search");
                assert_eq!(
                    serde_json::from_str::<Value>(arguments).unwrap(),
                    json!({"type": "search", "query": "effect 4"})
                );
            }
            other => panic!("unexpected tool call event: {other:?}"),
        }
        assert!(matches!(
            &events[1],
            ProviderEvent::ToolCallMeta { index: 0, native }
                if native == &json!({"itemId": "ws_1"})
        ));
        assert!(matches!(
            &events[2],
            ProviderEvent::ToolResult {
                id,
                name,
                content,
                is_error: false,
                result_type: None,
                native: Some(native),
            } if id == "ws_1"
                && name == "web_search"
                && content.as_ref() == &item
                && native.as_ref() == &json!({"itemId": "ws_1"})
        ));

        let image_item = json!({
            "type": "image_generation_call",
            "id": "ig_1",
            "status": "completed",
            "result": "AQID",
            "output_format": "png",
        });
        let events = parser
            .parse_event(
                &json!({"type": "response.output_item.done", "item": image_item}).to_string(),
            )
            .unwrap();
        assert!(matches!(
            &events[1],
            ProviderEvent::ToolCallMeta { native, .. }
                if native == &json!({"itemId": "ig_1"})
        ));
        assert!(matches!(
            &events[2],
            ProviderEvent::ToolResult { id, name, content, is_error: false, result_type: Some(result_type), native: Some(native) }
                if id == "ig_1"
                    && name == "image_generation"
                    && result_type == "content"
                    && content.as_ref() == &json!([{
                        "type": "file",
                        "uri": "data:image/png;base64,AQID",
                        "mime": "image/png",
                    }])
                    && native.as_ref() == &json!({"itemId": "ig_1"})
        ));

        let invalid = parser
            .parse_event(
                &json!({
                    "type": "response.output_item.done",
                    "item": {
                        "type": "image_generation_call",
                        "id": "ig_bad",
                        "status": "completed",
                        "result": "%%%",
                    },
                })
                .to_string(),
            )
            .unwrap_err();
        assert!(
            matches!(&invalid, ProviderError::InvalidOutput { message, status: Some(200) } if message.contains("invalid image base64")),
            "{invalid}"
        );
        assert!(!invalid.is_retryable());
        let malformed = parser
            .parse_event(
                &json!({
                    "type": "response.output_item.done",
                    "item": {
                        "type": "image_generation_call",
                        "id": "ig_bad",
                        "result": 5,
                    },
                })
                .to_string(),
            )
            .unwrap_err();
        assert!(
            matches!(&malformed, ProviderError::InvalidOutput { message, .. } if message.contains("malformed image_generation_call")),
            "{malformed}"
        );
    }

    fn hosted_call_scoped(
        id: &str,
        name: &str,
        content: Value,
        is_error: bool,
        result_type: Option<&str>,
        metadata_key: &str,
    ) -> ToolCall {
        ToolCall::function(id, name, "{}")
            .with_provider_executed(true)
            .with_hosted_result(Some(HostedToolResult {
                content,
                is_error,
                result_type: result_type.map(str::to_string),
                metadata_key: Some(metadata_key.to_string()),
                native: Some(json!({"itemId": id})),
            }))
    }

    fn hosted_call(
        id: &str,
        name: &str,
        content: Value,
        is_error: bool,
        result_type: Option<&str>,
    ) -> ToolCall {
        hosted_call_scoped(id, name, content, is_error, result_type, "openai")
    }

    fn hosted_body(config: &ProviderConfig, messages: &[ChatMessage], store: bool) -> Value {
        build_body(&RequestBody {
            config,
            messages,
            tools: &[],
            customs: &HashMap::new(),
            temperature: 0.0,
            effort: None,
            verbosity: None,
            max_output_tokens: None,
            cache: CacheSetting::None,
            affinity: None,
            native: Some(&json!({"store": store})),
        })
        .unwrap()
    }

    #[test]
    fn replays_hosted_tool_items_and_portable_fallbacks() {
        let config = test_config("openai", "gpt-5.6");
        let item = json!({"type": "web_search_call", "id": "ws_1", "status": "completed"});
        for store in [false, true] {
            let messages = vec![
                ChatMessage::user("Search."),
                ChatMessage::assistant_tool_calls(
                    None,
                    vec![hosted_call("ws_1", "web_search", item.clone(), false, None)],
                ),
                ChatMessage::user("Continue."),
            ];
            let body = hosted_body(&config, &messages, store);
            assert_eq!(
                body["input"],
                json!([
                    {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Search."}]},
                    item,
                    {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Continue."}]},
                ])
            );
        }

        let failed = ChatMessage::assistant_tool_calls(
            None,
            vec![hosted_call(
                "ws_failed",
                "web_search",
                json!({"code": "search_failed", "message": "Search unavailable"}),
                true,
                None,
            )],
        );
        let body = hosted_body(&config, &[failed], true);
        assert_eq!(
            body["input"],
            json!([{
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "{\"code\":\"search_failed\",\"message\":\"Search unavailable\"}",
                }],
            }])
        );

        let image = ChatMessage::assistant_tool_calls(
            None,
            vec![hosted_call(
                "ig_1",
                "image_generation",
                json!([{
                    "type": "file",
                    "uri": "data:image/png;base64,AQID",
                    "mime": "image/png",
                }]),
                false,
                Some("content"),
            )],
        );
        let body = hosted_body(&config, &[image], false);
        assert_eq!(
            body["input"],
            json!([{
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_image",
                    "image_url": "data:image/png;base64,AQID",
                    "detail": "auto",
                }],
            }])
        );

        let unknown = json!({"type": "future_call", "id": "future_1", "status": "completed"});
        let unknown_call = ChatMessage::assistant_tool_calls(
            None,
            vec![hosted_call(
                "future_1",
                "future",
                unknown.clone(),
                false,
                None,
            )],
        );
        let body = hosted_body(&config, &[unknown_call], true);
        assert_eq!(
            body["input"][0]["content"][0]["text"],
            json!(serde_json::to_string(&unknown).unwrap())
        );

        let foreign = test_config("xai", "grok");
        let messages = vec![ChatMessage::assistant_tool_calls(
            None,
            vec![hosted_call("ws_1", "web_search", item.clone(), false, None)],
        )];
        let body = hosted_body(&foreign, &messages, true);
        assert_eq!(
            body["input"][0]["content"][0]["text"],
            json!(serde_json::to_string(&item).unwrap())
        );
    }

    #[test]
    fn replays_assistant_media_as_portable_image_input() {
        let config = test_config("openai", "gpt-5.6");
        let messages = vec![
            ChatMessage::user("Draw a cat"),
            ChatMessage {
                role: "assistant".to_string(),
                content: Some("Here it is.".to_string()),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                images: vec![crate::ImagePart {
                    url: "data:image/png;base64,AQID".to_string(),
                    note: String::new(),
                    mime_type: None,
                    native: None,
                }],
                reasoning: Vec::new(),
                text_native: None,
                compaction: None,
            },
            ChatMessage::user("Make it orange"),
        ];
        let body = hosted_body(&config, &messages, false);
        assert_eq!(
            body["input"],
            json!([
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Draw a cat"}]},
                {"type": "message", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "Here it is."}]},
                {
                    "type": "message",
                    "role": "user",
                    "content": [{
                        "type": "input_image",
                        "image_url": "data:image/png;base64,AQID",
                        "detail": "auto",
                    }],
                },
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Make it orange"}]},
            ])
        );
    }

    #[test]
    fn lowers_media_kinds_files_audio_detail_and_xai_video() {
        let config = test_config("openai", "gpt-5");
        let scoped =
            |payload: Value| crate::NativeContent::new(payload, "openai", "gpt-5", "openai");
        let messages = vec![ChatMessage::user_with_images(
            "files",
            vec![
                crate::ImagePart {
                    url: "data:application/pdf;base64,JVBERi0xLjQ=".to_string(),
                    note: "report.pdf".to_string(),
                    mime_type: None,
                    native: None,
                },
                crate::ImagePart {
                    url: "data:audio/mpeg;base64,SUQz".to_string(),
                    note: String::new(),
                    mime_type: None,
                    native: None,
                },
                crate::ImagePart {
                    url: "data:audio/pcm;base64,AAAA".to_string(),
                    note: String::new(),
                    mime_type: Some("audio/pcm".to_string()),
                    native: None,
                },
                crate::ImagePart {
                    url: "https://example.test/report.pdf".to_string(),
                    note: String::new(),
                    mime_type: Some("application/pdf".to_string()),
                    native: Some(scoped(json!({"detail": "high"}))),
                },
                crate::ImagePart {
                    url: "https://example.test/clip.mp4".to_string(),
                    note: String::new(),
                    mime_type: Some("video/mp4".to_string()),
                    native: None,
                },
                crate::ImagePart {
                    url: "data:image/png;base64,AAAA".to_string(),
                    note: String::new(),
                    mime_type: Some("image/webp".to_string()),
                    native: Some(scoped(json!({"detail": "low"}))),
                },
            ],
        )];
        let customs = HashMap::new();
        let build = |config: &ProviderConfig, messages: &[ChatMessage]| {
            build_body(&RequestBody {
                config,
                messages,
                tools: &[],
                customs: &customs,
                temperature: 0.0,
                effort: None,
                verbosity: None,
                max_output_tokens: None,
                cache: CacheSetting::None,
                affinity: None,
                native: None,
            })
        };
        let body = build(&config, &messages).unwrap();
        assert_eq!(
            body["input"],
            json!([{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "files\n- report.pdf"},
                    {
                        "type": "input_file",
                        "filename": "report.pdf",
                        "file_data": "data:application/pdf;base64,JVBERi0xLjQ=",
                    },
                    {
                        "type": "input_audio",
                        "audio_url": "data:audio/mpeg;base64,SUQz",
                    },
                    {
                        "type": "input_audio",
                        "audio_url": "data:audio/pcm;base64,AAAA",
                        "format": {"type": "audio/pcm"},
                    },
                    {
                        "type": "input_file",
                        "file_url": "https://example.test/report.pdf",
                        "detail": "high",
                    },
                    {"type": "input_video", "video_url": "https://example.test/clip.mp4"},
                    {
                        "type": "input_image",
                        "image_url": "data:image/webp;base64,AAAA",
                        "detail": "low",
                    },
                ],
            }])
        );

        let invalid_detail = vec![ChatMessage::user_with_images(
            "",
            vec![crate::ImagePart {
                url: "data:image/png;base64,AAAA".to_string(),
                note: String::new(),
                mime_type: Some("image/png".to_string()),
                native: Some(scoped(json!({"detail": 5}))),
            }],
        )];
        let error = build(&config, &invalid_detail).unwrap_err();
        assert!(error.to_string().contains("media detail"), "{error}");

        let xai = test_config("xai", "grok-4.5");
        let xai_messages = vec![ChatMessage::user_with_images(
            "",
            vec![
                crate::ImagePart {
                    url: "https://example.test/clip.mp4".to_string(),
                    note: String::new(),
                    mime_type: Some("video/mp4".to_string()),
                    native: None,
                },
                crate::ImagePart {
                    url: "data:video/quicktime;base64,AAAA".to_string(),
                    note: "clip.mov".to_string(),
                    mime_type: Some("video/quicktime".to_string()),
                    native: None,
                },
                crate::ImagePart {
                    url: "https://example.test/image.png".to_string(),
                    note: String::new(),
                    mime_type: Some("image/png".to_string()),
                    native: None,
                },
            ],
        )];
        let body = build(&xai, &xai_messages).unwrap();
        assert_eq!(
            body["input"],
            json!([{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "- clip.mov"},
                    {
                        "type": "input_file",
                        "filename": "file",
                        "file_url": "https://example.test/clip.mp4",
                    },
                    {
                        "type": "input_file",
                        "filename": "clip.mov",
                        "file_data": "data:video/quicktime;base64,AAAA",
                    },
                    {
                        "type": "input_image",
                        "image_url": "https://example.test/image.png",
                        "detail": "auto",
                    },
                ],
            }])
        );
    }

    #[test]
    fn stream_parser_scopes_xai_hosted_tools_and_schema_parity() {
        let mut xai = ResponsesStreamParser::for_config(&test_config("xai", "grok-4.5"));
        let search = json!({
            "type": "x_search_call",
            "id": "x_search_1",
            "status": "completed",
            "action": {"query": "news"},
        });
        let events = xai
            .parse_event(&json!({"type": "response.output_item.done", "item": search}).to_string())
            .unwrap();
        assert!(matches!(
            &events[0],
            ProviderEvent::ToolCall { id: Some(id), name: Some(name), arguments: Some(arguments), provider_executed: true, .. }
                if id == "x_search_1"
                    && name == "x_search"
                    && serde_json::from_str::<Value>(arguments).unwrap() == json!({"query": "news"})
        ));
        assert!(matches!(
            &events[1],
            ProviderEvent::ToolCallMeta { native, .. }
                if native == &json!({"itemId": "x_search_1"})
        ));
        assert!(matches!(
            &events[2],
            ProviderEvent::ToolResult { id, name, content, is_error: false, result_type: None, native: Some(native) }
                if id == "x_search_1"
                    && name == "x_search"
                    && content.as_ref() == &search
                    && native.as_ref() == &json!({"itemId": "x_search_1"})
        ));

        let image = json!({
            "type": "image_generation_call",
            "id": "ig_1",
            "status": "completed",
            "result": "AQID",
        });
        let events = xai
            .parse_event(&json!({"type": "response.output_item.done", "item": image}).to_string())
            .unwrap();
        assert!(matches!(
            &events[2],
            ProviderEvent::ToolResult { id, name, content, is_error: false, result_type: None, .. }
                if id == "ig_1" && name == "image_generation" && content.as_ref() == &image
        ));
        // OpenAI extensions are not xAI hosted tools.
        let openai_only = json!({
            "type": "computer_call",
            "id": "computer_1",
            "status": "completed",
        });
        assert!(
            xai.parse_event(
                &json!({"type": "response.output_item.done", "item": openai_only}).to_string()
            )
            .unwrap()
            .is_empty()
        );

        let mut openai = ResponsesStreamParser::default();
        assert!(
            openai
                .parse_event(
                    &json!({"type": "response.output_item.done", "item": search}).to_string()
                )
                .unwrap()
                .is_empty()
        );
        let odd = openai
            .parse_event(
                &json!({
                    "type": "response.output_item.done",
                    "item": {
                        "type": "image_generation_call",
                        "id": "ig_gif",
                        "status": 7,
                        "result": "AQID",
                        "output_format": "gif",
                    },
                })
                .to_string(),
            )
            .unwrap();
        assert!(matches!(
            &odd[2],
            ProviderEvent::ToolResult { content, result_type: Some(result_type), .. }
                if result_type == "content"
                    && content.as_ref() == &json!([{
                        "type": "file",
                        "uri": "data:image/gif;base64,AQID",
                        "mime": "image/gif",
                    }])
        ));
    }

    #[test]
    fn replays_hosted_tools_only_for_matching_route_metadata_and_shape() {
        let xai = test_config("xai", "grok-4.5");
        let x_search = json!({
            "type": "x_search_call",
            "id": "x_search_1",
            "status": "completed",
            "action": {"query": "news"},
        });
        let web = json!({"type": "web_search_call", "id": "ws_1", "status": "completed"});
        let image = json!({
            "type": "image_generation_call",
            "id": "ig_1",
            "status": "completed",
            "result": "AQID",
        });
        let computer = json!({
            "type": "computer_call",
            "id": "computer_1",
            "status": "completed",
        });
        let messages = vec![
            ChatMessage::assistant_tool_calls(
                None,
                vec![hosted_call_scoped(
                    "x_search_1",
                    "x_search",
                    x_search.clone(),
                    false,
                    None,
                    "xai",
                )],
            ),
            ChatMessage::assistant_tool_calls(
                None,
                vec![hosted_call_scoped(
                    "ws_1",
                    "web_search",
                    web.clone(),
                    false,
                    None,
                    "xai",
                )],
            ),
            ChatMessage::assistant_tool_calls(
                None,
                vec![hosted_call_scoped(
                    "ig_1",
                    "image_generation",
                    image.clone(),
                    false,
                    None,
                    "xai",
                )],
            ),
            ChatMessage::assistant_tool_calls(
                None,
                vec![hosted_call_scoped(
                    "computer_1",
                    "computer_use",
                    computer.clone(),
                    false,
                    None,
                    "xai",
                )],
            ),
        ];
        let body = hosted_body(&xai, &messages, true);
        assert_eq!(
            body["input"],
            json!([
                x_search,
                web,
                image,
                {
                    "type": "message",
                    "role": "user",
                    "content": [{
                        "type": "input_text",
                        "text": serde_json::to_string(&computer).unwrap(),
                    }],
                },
            ])
        );

        // Wrong metadata key, invalid id, and malformed item shape fall back.
        let openai = test_config("openai", "gpt-5.6");
        let bad_key = ChatMessage::assistant_tool_calls(
            None,
            vec![hosted_call_scoped(
                "x_search_1",
                "x_search",
                x_search.clone(),
                false,
                None,
                "xai",
            )],
        );
        let body = hosted_body(&openai, &[bad_key], true);
        assert_eq!(body["input"][0]["content"][0]["type"], json!("input_text"));

        let bad_id_item =
            json!({"type": "web_search_call", "id": "bad ref", "status": "completed"});
        let bad_id = ChatMessage::assistant_tool_calls(
            None,
            vec![hosted_call_scoped(
                "bad ref",
                "web_search",
                bad_id_item.clone(),
                false,
                None,
                "openai",
            )],
        );
        let body = hosted_body(&openai, &[bad_id], true);
        assert_eq!(body["input"][0]["content"][0]["type"], json!("input_text"));

        let bad_shape = json!({"type": "web_search_call", "id": "ws_1", "action": "search"});
        let malformed = ChatMessage::assistant_tool_calls(
            None,
            vec![hosted_call_scoped(
                "ws_1",
                "web_search",
                bad_shape.clone(),
                false,
                None,
                "openai",
            )],
        );
        let body = hosted_body(&openai, &[malformed], true);
        assert_eq!(body["input"][0]["content"][0]["type"], json!("input_text"));
    }

    #[test]
    fn lowers_compaction_replay_and_rejects_wrong_provider_or_missing_encrypted() {
        let config = test_config("openai", "gpt-5");
        let customs = HashMap::new();
        let message = ChatMessage::assistant("").with_compaction(Some(ChatCompaction::encrypted(
            "openai",
            Some("cmp_1".to_string()),
            "opaque",
        )));
        let body = build_body(&RequestBody {
            config: &config,
            messages: &[ChatMessage::user("hi"), message],
            tools: &[],
            customs: &customs,
            temperature: 0.0,
            effort: None,
            verbosity: None,
            max_output_tokens: None,
            cache: crate::cache::CacheSetting::None,
            affinity: None,
            native: None,
        })
        .unwrap();
        assert_eq!(
            body["input"][1],
            json!({"type": "compaction", "id": "cmp_1", "encrypted_content": "opaque"})
        );

        let wrong = ChatMessage::assistant("").with_compaction(Some(ChatCompaction::encrypted(
            "anthropic",
            None,
            "opaque",
        )));
        let error = build_body(&RequestBody {
            config: &config,
            messages: &[wrong],
            tools: &[],
            customs: &customs,
            temperature: 0.0,
            effort: None,
            verbosity: None,
            max_output_tokens: None,
            cache: crate::cache::CacheSetting::None,
            affinity: None,
            native: None,
        })
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Compaction state must be replayed to its originating provider and API")
        );

        let summary = ChatMessage::assistant("").with_compaction(Some(ChatCompaction::summary(
            "openai",
            Some("note".to_string()),
        )));
        let error = build_body(&RequestBody {
            config: &config,
            messages: &[summary],
            tools: &[],
            customs: &customs,
            temperature: 0.0,
            effort: None,
            verbosity: None,
            max_output_tokens: None,
            cache: crate::cache::CacheSetting::None,
            affinity: None,
            native: None,
        })
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Compaction state must be replayed to its originating provider and API")
        );
    }

    #[test]
    fn compaction_body_transforms_match_upstream_contracts() {
        let body = json!({
            "model": "gpt-5",
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
            "store": false,
            "stream": true,
            "temperature": 0,
            "max_output_tokens": 100,
            "context_management": [{"type": "compaction", "compact_threshold": 1000}],
            "tool_choice": "required",
            "text": {"verbosity": "low"},
            "reasoning": {"effort": "high"},
            "tools": [{"type": "function", "name": "read"}],
            "prompt_cache_key": "chat-1",
        });
        let endpoint = compact_endpoint_body(body.clone()).unwrap();
        let endpoint_object = endpoint.as_object().unwrap();
        for key in [
            "stream",
            "store",
            "temperature",
            "max_output_tokens",
            "context_management",
            "tool_choice",
        ] {
            assert!(
                !endpoint_object.contains_key(key),
                "{key} leaked into /compact"
            );
        }
        assert_eq!(endpoint["reasoning"], json!({"effort": "high"}));
        assert_eq!(endpoint["prompt_cache_key"], json!("chat-1"));
        assert_eq!(endpoint["tools"][0]["name"], json!("read"));

        let trigger = compact_trigger_body(body.clone()).unwrap();
        assert_eq!(
            trigger["input"].as_array().unwrap().last().unwrap(),
            &json!({"type": "compaction_trigger"})
        );
        for key in [
            "store",
            "stream",
            "temperature",
            "max_output_tokens",
            "context_management",
            "tool_choice",
            "text",
            "reasoning",
            "tools",
            "prompt_cache_key",
        ] {
            assert_eq!(trigger.get(key), body.get(key), "trigger changed {key}");
        }
    }

    #[test]
    fn parses_compaction_endpoint_replacement_window() {
        let config = test_config("openai", "gpt-5");
        let value = json!({
            "object": "response.compaction",
            "output": [
                {"type": "message", "role": "developer", "content": "system"},
                {
                    "type": "message",
                    "id": "msg_u",
                    "role": "user",
                    "status": "completed",
                    "content": [
                        {"type": "input_text", "text": "kept"},
                        {"type": "input_image", "image_url": "data:image/png;base64,AQID", "detail": "high"},
                    ],
                },
                {
                    "type": "reasoning",
                    "id": "rs_1",
                    "summary": [{"type": "summary_text", "text": "thought"}],
                    "encrypted_content": "enc",
                },
                {"type": "compaction", "id": "cmp_1", "encrypted_content": "opaque"},
                {
                    "type": "message",
                    "id": "msg_a",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "answer"}],
                },
            ],
            "usage": {"input_tokens": 10, "output_tokens": 2, "total_tokens": 12},
        });
        let parsed = parse_compaction_response(&value, &config).unwrap();
        assert_eq!(parsed.messages.len(), 4);
        assert_eq!(parsed.messages[0].role, "user");
        assert_eq!(parsed.messages[0].content.as_deref(), Some("kept"));
        assert_eq!(parsed.messages[0].images.len(), 1);
        assert_eq!(
            parsed.messages[0].images[0].url,
            "data:image/png;base64,AQID"
        );
        assert_eq!(
            parsed.messages[0].images[0]
                .native
                .as_ref()
                .and_then(|native| native.native.as_ref())
                .and_then(|native| native.get("detail")),
            Some(&json!("high"))
        );
        assert_eq!(parsed.messages[1].reasoning.len(), 1);
        assert_eq!(parsed.messages[1].reasoning[0].text, "thought");
        assert_eq!(
            parsed.messages[1].reasoning[0].native,
            Some(json!({"itemId": "rs_1", "reasoningEncryptedContent": "enc"}))
        );
        let compaction = parsed.messages[2].compaction.as_ref().unwrap();
        assert_eq!(compaction.provider, "openai");
        assert_eq!(compaction.id.as_deref(), Some("cmp_1"));
        assert_eq!(compaction.encrypted.as_deref(), Some("opaque"));
        assert_eq!(parsed.messages[3].content.as_deref(), Some("answer"));
        assert_eq!(parsed.usage.unwrap().total_tokens, 12);

        let missing = json!({
            "object": "response.compaction",
            "output": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "x"}]}],
        });
        let error = parse_compaction_response(&missing, &config).unwrap_err();
        assert!(error.to_string().contains("did not contain a checkpoint"));
        let wrong = json!({"object": "response", "output": []});
        let error = parse_compaction_response(&wrong, &config).unwrap_err();
        assert!(error.to_string().contains("Invalid compaction response"));
    }

    #[test]
    fn checkpoint_parser_accumulates_and_validates_compaction_sse() {
        let mut parser = ResponsesCheckpointParser::new("openai".to_string());
        assert!(
            !parser
                .parse_event(r#"{"type":"response.created","response":{"id":"resp_1"}}"#)
                .unwrap()
        );
        let checkpoint =
            json!({"type": "compaction", "id": "cmp_1", "encrypted_content": "opaque"});
        assert!(!parser
            .parse_event(&json!({"type":"response.output_item.added","output_index":0,"item":checkpoint}).to_string())
            .unwrap());
        assert!(
            !parser
                .parse_event(
                    &json!({"type":"response.output_item.done","output_index":0,"item":checkpoint})
                        .to_string()
                )
                .unwrap()
        );
        let terminal = json!({
            "type": "response.completed",
            "response": {
                "id": "resp_1",
                "status": "completed",
                "output": [checkpoint],
                "usage": {"input_tokens": 5, "output_tokens": 1},
            },
        });
        assert!(parser.parse_event(&terminal.to_string()).unwrap());
        let response = parser.finish().unwrap();
        assert_eq!(response.response_id, "resp_1");
        assert_eq!(response.checkpoint.id.as_deref(), Some("cmp_1"));
        assert_eq!(response.checkpoint.encrypted.as_deref(), Some("opaque"));
        assert_eq!(response.usage.unwrap().input_tokens, 5);

        let mut missing = ResponsesCheckpointParser::new("openai".to_string());
        let error = missing
            .parse_event(
                &json!({"type":"response.output_item.done","output_index":0,"item":{"type":"compaction","id":"cmp_bad"}})
                    .to_string(),
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("missing its encrypted content"),
            "{error}"
        );

        let mut changed = ResponsesCheckpointParser::new("openai".to_string());
        changed
            .parse_event(
                &json!({"type":"response.output_item.done","output_index":0,"item":{"type":"compaction","id":"cmp_1","encrypted_content":"a"}})
                    .to_string(),
            )
            .unwrap();
        let error = changed
            .parse_event(
                &json!({"type":"response.output_item.done","output_index":0,"item":{"type":"compaction","id":"cmp_1","encrypted_content":"b"}})
                    .to_string(),
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("changed after completion"),
            "{error}"
        );

        let mut incomplete = ResponsesCheckpointParser::new("openai".to_string());
        let error = incomplete
            .parse_event(r#"{"type":"response.incomplete","response":{"id":"resp_1"}}"#)
            .unwrap_err();
        assert!(error.to_string().contains("incomplete"), "{error}");

        let mut two = ResponsesCheckpointParser::new("openai".to_string());
        let error = two
            .parse_event(
                &json!({
                    "type":"response.completed",
                    "response":{"id":"resp_1","output":[
                        {"type":"compaction","id":"a_1","encrypted_content":"a"},
                        {"type":"compaction","id":"b_1","encrypted_content":"b"},
                    ]},
                })
                .to_string(),
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("exactly one checkpoint"),
            "{error}"
        );
    }

    #[test]
    fn responses_parser_emits_and_recovers_compaction_checkpoints() {
        let config = test_config("openai", "gpt-5");
        let mut parser = ResponsesStreamParser::for_config(&config);
        let checkpoint =
            json!({"type": "compaction", "id": "cmp_1", "encrypted_content": "opaque"});
        let events = parser
            .parse_event(
                &json!({"type":"response.output_item.done","output_index":0,"item":checkpoint})
                    .to_string(),
            )
            .unwrap();
        assert!(matches!(
            &events[0],
            ProviderEvent::Compaction { provider, id: Some(id), text: None, encrypted: Some(encrypted) }
                if provider == "openai" && id == "cmp_1" && encrypted == "opaque"
        ));
        assert!(
            parser
                .parse_event(
                    &json!({"type":"response.output_item.done","output_index":0,"item":checkpoint})
                        .to_string()
                )
                .unwrap()
                .is_empty()
        );

        let error = parser
            .parse_event(
                r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"compaction","id":"cmp_bad"}}"#,
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("missing its encrypted content"),
            "{error}"
        );

        let mut recovered = ResponsesStreamParser::for_config(&config);
        let events = recovered
            .parse_event(
                &json!({
                    "type":"response.completed",
                    "response":{"output":[{"type":"compaction","encrypted_content":"opaque"}]},
                })
                .to_string(),
            )
            .unwrap();
        let id = events.iter().find_map(|event| match event {
            ProviderEvent::Compaction {
                provider,
                id: Some(id),
                encrypted: Some(encrypted),
                ..
            } if provider == "openai" && encrypted == "opaque" => Some(id.clone()),
            _ => None,
        });
        assert!(
            id.as_ref()
                .is_some_and(|id| id.starts_with("cmp_") && id.len() == 36),
            "{id:?}"
        );

        let mut unsafe_order = ResponsesStreamParser::for_config(&config);
        unsafe_order
            .parse_event(
                r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"msg_1","role":"assistant","content":[{"type":"output_text","text":"pre"}]}}"#,
            )
            .unwrap();
        let error = unsafe_order
            .parse_event(
                r#"{"type":"response.completed","response":{"output":[{"type":"compaction","id":"cmp_2","encrypted_content":"opaque"}]}}"#,
            )
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Cannot recover a compaction checkpoint"),
            "{error}"
        );

        let mut safe_order = ResponsesStreamParser::for_config(&config);
        safe_order
            .parse_event(
                r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"compaction","id":"cmp_1"}}"#,
            )
            .unwrap();
        safe_order
            .parse_event(
                r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"compaction","id":"cmp_1","encrypted_content":"opaque"}}"#,
            )
            .unwrap();
        safe_order
            .parse_event(
                r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"message","id":"msg_1","role":"assistant","content":[]}}"#,
            )
            .unwrap();
        let delta = safe_order
            .parse_event(
                r#"{"type":"response.output_text.delta","output_index":1,"item_id":"msg_1","content_index":0,"delta":"after"}"#,
            )
            .unwrap();
        assert!(
            delta
                .iter()
                .any(|event| matches!(event, ProviderEvent::Text(text) if text == "after"))
        );
        let events = safe_order
            .parse_event(
                r#"{"type":"response.completed","response":{"output":[{"type":"compaction","id":"cmp_1","encrypted_content":"opaque"},{"type":"message","id":"msg_1","role":"assistant","content":[{"type":"output_text","text":"after"}]}]}}"#,
            )
            .unwrap();
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ProviderEvent::Text(_)))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ProviderEvent::Done { .. }))
        );
    }
    #[test]
    fn lowers_assistant_message_phase_metadata_and_rejects_malformed() {
        let config = test_config("openai", "gpt-5");
        let scoped =
            |payload: Value| crate::NativeContent::new(payload, "openai", "gpt-5", "openai");
        let messages = vec![
            ChatMessage::user("hi"),
            ChatMessage::assistant("checking").with_text_native(Some(scoped(
                json!({"itemId": "msg_1", "phase": "commentary"}),
            ))),
            ChatMessage::assistant("done")
                .with_text_native(Some(scoped(json!({"itemId": "msg_2", "phase": null})))),
            ChatMessage::assistant("plain")
                .with_text_native(Some(scoped(json!({"itemId": "msg_3"})))),
        ];
        let body = hosted_body(&config, &messages, false);
        assert_eq!(
            body["input"][1],
            json!({
                "type": "message",
                "id": "msg_1",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": "checking"}],
                "phase": "commentary",
            })
        );
        assert_eq!(body["input"][2]["id"], json!("msg_2"));
        assert_eq!(body["input"][2]["phase"], Value::Null);
        assert_eq!(body["input"][3]["id"], json!("msg_3"));
        assert!(body["input"][3].get("phase").is_none());

        let foreign =
            ChatMessage::assistant("foreign").with_text_native(Some(crate::NativeContent::new(
                json!({"itemId": "msg_x", "phase": "not-a-phase"}),
                "anthropic",
                "claude",
                "openai",
            )));
        let body = hosted_body(&config, &[foreign], false);
        assert_eq!(
            body["input"][0],
            json!({
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": "foreign"}],
            })
        );

        let invalid = ChatMessage::assistant("bad").with_text_native(Some(scoped(
            json!({"itemId": "msg_bad", "phase": "summary"}),
        )));
        let error = build_body(&RequestBody {
            config: &config,
            messages: &[invalid],
            tools: &[],
            customs: &HashMap::new(),
            temperature: 0.0,
            effort: None,
            verbosity: None,
            max_output_tokens: None,
            cache: CacheSetting::None,
            affinity: None,
            native: None,
        })
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Invalid assistant message phase"),
            "{error}"
        );
    }

    #[test]
    fn stream_parser_carries_message_phase_metadata() {
        let mut parser = ResponsesStreamParser::default();
        let mut events = parser
            .parse_event(
                r#"{"type":"response.output_item.added","output_index":0,"item":{"id":"msg_1","type":"message","role":"assistant","status":"in_progress","phase":"commentary","content":[]}}"#,
            )
            .unwrap();
        assert!(events.is_empty());
        events.extend(
            parser
                .parse_event(
                    r#"{"type":"response.output_text.delta","output_index":0,"item_id":"msg_1","content_index":0,"delta":"note"}"#,
                )
                .unwrap(),
        );
        events.extend(
            parser
                .parse_event(
                    r#"{"type":"response.output_item.done","output_index":0,"item":{"id":"msg_1","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"note"}]}}"#,
                )
                .unwrap(),
        );
        events.extend(
            parser
                .parse_event(
                    r#"{"type":"response.output_item.added","output_index":1,"item":{"id":"msg_2","type":"message","role":"assistant","status":"in_progress","content":[]}}"#,
                )
                .unwrap(),
        );
        events.extend(
            parser
                .parse_event(
                    r#"{"type":"response.output_item.done","output_index":1,"item":{"id":"msg_2","type":"message","role":"assistant","status":"completed","phase":null,"content":[{"type":"output_text","text":"answer"}]}}"#,
                )
                .unwrap(),
        );
        assert_eq!(
            events,
            vec![
                ProviderEvent::TextStart {
                    native: Some(json!({"itemId": "msg_1", "phase": "commentary"}))
                },
                ProviderEvent::Text("note".to_string()),
                ProviderEvent::TextEnd {
                    native: Some(json!({"itemId": "msg_1", "phase": "commentary"})),
                    text: Some("note".to_string()),
                },
                ProviderEvent::TextStart {
                    native: Some(json!({"itemId": "msg_2", "phase": null}))
                },
                ProviderEvent::TextEnd {
                    native: Some(json!({"itemId": "msg_2", "phase": null})),
                    text: Some("answer".to_string()),
                },
            ]
        );
    }
}
