//! Gemini Generate Content protocol: request lowering and SSE stream parser.
//!
//! Ports upstream `vendor/opencode/packages/ai/src/protocols/gemini.ts` for
//! Stark's message/tool surface, including `thoughtSignature` replay on
//! reasoning, visible-text and function-call parts (with upstream's
//! skip-signature sentinel for unsigned Gemini 3 calls), tool-result media
//! lowering (nested function-response parts on Gemini 3 and legacy hoisted
//! media turns on Gemini 2.5), continuation-token request chaining with
//! continued-usage aggregation, and native generation options (`cachedContent`,
//! `safetySettings`, `serviceTier`, `thinkingConfig` with budget fitting,
//! generation options from native settings, and unknown `generationConfig`
//! keys, plus `toolChoice` function-calling modes, and inline media output
//! replay on assistant messages). Remote video `fileData` references and
//! multiple visible text blocks (flattened into one assistant text part) are
//! not yet represented by Stark's contract.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::{
    ChatMessage, ImagePart, ProviderConfig, ProviderError, ProviderEvent, ProviderMedia,
    ProviderProtocol, Usage, js_json, normalize_reasoning_effort,
};

const SKIP_THOUGHT_SIGNATURE_VALIDATOR: &str = "skip_thought_signature_validator";
const CONTENT_FILTER_REASONS: &[&str] = &[
    "IMAGE_SAFETY",
    "RECITATION",
    "SAFETY",
    "BLOCKLIST",
    "PROHIBITED_CONTENT",
    "SPII",
    "MODEL_ARMOR",
    "IMAGE_PROHIBITED_CONTENT",
    "IMAGE_RECITATION",
    "LANGUAGE",
];

pub(crate) fn endpoint(config: &ProviderConfig) -> String {
    let base = config.base_url.trim_end_matches('/');
    let suffix = format!(
        "/models/{}:streamGenerateContent?alt=sse",
        config.model.trim()
    );
    if base.ends_with(":streamGenerateContent?alt=sse") {
        base.to_string()
    } else {
        format!("{base}{suffix}")
    }
}

/// Update continuation checkpoint state from one SSE data frame, matching
/// upstream `GeminiCheckpoint` decoding and transport token retention.
pub(crate) fn update_checkpoint(
    data: &str,
    token: &mut Option<String>,
    finish_reason: &mut Option<String>,
) {
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        return;
    };
    let Some(candidate) = value
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|candidates| candidates.first())
        .and_then(Value::as_object)
    else {
        return;
    };
    let finish = match candidate.get("finishReason") {
        None | Some(Value::Null) => None,
        Some(Value::String(reason))
            if reason.is_empty() || reason == "FINISH_REASON_UNSPECIFIED" =>
        {
            None
        }
        Some(Value::String(reason)) => Some(reason.clone()),
        Some(_) => return,
    };
    let next_token = match candidate.get("continuationToken") {
        None | Some(Value::Null) => None,
        Some(Value::String(token)) => Some(token.clone()),
        Some(_) => return,
    };
    *token = next_token.or_else(|| {
        if finish.is_some() {
            None
        } else {
            token.clone()
        }
    });
    if let Some(finish) = finish {
        *finish_reason = Some(finish);
    }
}

pub(crate) fn accepts_sse_frame(_event_name: &str, data: &str) -> bool {
    !data.is_empty() && data != "null" && data != ": keepalive" && data != "[DONE]"
}

pub(crate) struct RequestBody<'a> {
    pub config: &'a ProviderConfig,
    pub messages: &'a [ChatMessage],
    pub tools: &'a [Value],
    pub temperature: f64,
    pub effort: Option<&'a str>,
    pub max_output_tokens: Option<u64>,
    /// Resolved upstream model `native` provider options.
    pub native: Option<&'a Value>,
}

const MIN_THINKING_BUDGET: f64 = 512.0;

#[derive(Clone, Debug, Default)]
struct NativeOptions {
    cached_content: Option<String>,
    safety_settings: Option<Vec<Value>>,
    service_tier: Option<String>,
    thinking_config: Option<Map<String, Value>>,
    top_p: Option<Value>,
    top_k: Option<Value>,
    frequency_penalty: Option<Value>,
    presence_penalty: Option<Value>,
    seed: Option<Value>,
    stop: Vec<String>,
    max_tokens: Option<u64>,
    tool_choice: Option<crate::ToolChoice>,
    extra: Map<String, Value>,
}

fn parse_safety_settings(value: &Value) -> Option<Vec<Value>> {
    let items = value.as_array()?;
    let mut output = Vec::with_capacity(items.len());
    for item in items {
        let object = item.as_object()?;
        let category = object.get("category")?.as_str()?;
        let threshold = object.get("threshold")?.as_str()?;
        output.push(json!({"category": category, "threshold": threshold}));
    }
    Some(output)
}

fn parse_thinking_config(value: &Value) -> Option<Map<String, Value>> {
    let object = value.as_object()?;
    let mut output = Map::new();
    if let Some(budget) = object
        .get("thinkingBudget")
        .filter(|value| value.is_number())
    {
        output.insert("thinkingBudget".to_string(), budget.clone());
    }
    if let Some(include) = object
        .get("includeThoughts")
        .filter(|value| value.is_boolean())
    {
        output.insert("includeThoughts".to_string(), include.clone());
    }
    if let Some(level) = object.get("thinkingLevel").and_then(Value::as_str) {
        output.insert("thinkingLevel".to_string(), json!(level));
    }
    Some(output)
}

fn parse_native_options(native: Option<&Value>) -> Result<NativeOptions, ProviderError> {
    let mut parsed = NativeOptions::default();
    let Some(native) = native else {
        return Ok(parsed);
    };
    let object = native
        .as_object()
        .ok_or_else(|| invalid_request("Gemini provider options must be an object"))?;
    const KNOWN: [&str; 12] = [
        "cachedContent",
        "safetySettings",
        "serviceTier",
        "thinkingConfig",
        "topP",
        "topK",
        "frequencyPenalty",
        "presencePenalty",
        "seed",
        "stop",
        "maxTokens",
        "toolChoice",
    ];
    for (key, value) in object {
        if !KNOWN.contains(&key.as_str()) {
            parsed.extra.insert(key.clone(), value.clone());
        }
    }
    if let Some(cached) = object.get("cachedContent").and_then(Value::as_str) {
        parsed.cached_content = Some(cached.to_string());
    }
    if let Some(settings) = object.get("safetySettings")
        && let Some(settings) = parse_safety_settings(settings)
    {
        parsed.safety_settings = Some(settings);
    }
    if let Some(tier) = object.get("serviceTier").and_then(Value::as_str) {
        parsed.service_tier = Some(tier.to_string());
    }
    if let Some(thinking) = object.get("thinkingConfig")
        && let Some(thinking) = parse_thinking_config(thinking)
    {
        parsed.thinking_config = Some(thinking);
    }
    for (key, target) in [
        ("topP", &mut parsed.top_p),
        ("topK", &mut parsed.top_k),
        ("frequencyPenalty", &mut parsed.frequency_penalty),
        ("presencePenalty", &mut parsed.presence_penalty),
        ("seed", &mut parsed.seed),
    ] {
        if let Some(value) = object.get(key).filter(|value| value.is_number()) {
            *target = Some(value.clone());
        }
    }
    if let Some(stop) = object.get("stop").and_then(Value::as_array) {
        parsed.stop = stop
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
    }
    parsed.max_tokens = object.get("maxTokens").and_then(Value::as_u64);
    if let Some(tool_choice) = object.get("toolChoice") {
        parsed.tool_choice = Some(crate::parse_tool_choice(tool_choice)?);
    }
    Ok(parsed)
}

fn lower_tool_config(choice: &crate::ToolChoice) -> Value {
    match choice {
        crate::ToolChoice::Auto { .. } => {
            json!({"functionCallingConfig": {"mode": "AUTO"}})
        }
        crate::ToolChoice::None { .. } => {
            json!({"functionCallingConfig": {"mode": "NONE"}})
        }
        crate::ToolChoice::Required { .. } => {
            json!({"functionCallingConfig": {"mode": "ANY"}})
        }
        crate::ToolChoice::Tool { name, .. } => json!({
            "functionCallingConfig": {
                "mode": "ANY",
                "allowedFunctionNames": [name],
            }
        }),
    }
}

fn fit_thinking_budget(budget: &mut Value, max_tokens: Option<u64>) {
    let Some(max_tokens) = max_tokens else {
        return;
    };
    let Some(value) = budget.as_f64() else {
        return;
    };
    let maximum = max_tokens as f64;
    if value > maximum / 2.0 {
        let fitted = (maximum / 2.0).floor().max(MIN_THINKING_BUDGET);
        *budget = json!(fitted as u64);
    }
}

fn invalid_request(message: impl Into<String>) -> ProviderError {
    ProviderError::HttpStatus {
        status: 400,
        body: message.into(),
        retry_after: None,
        retryable: None,
    }
}

fn omits_function_call_ids(model_id: &str) -> bool {
    let lowered = model_id.to_ascii_lowercase();
    let rest = lowered
        .strip_prefix("gemini-live-")
        .or_else(|| lowered.strip_prefix("gemini-"));
    let Some(rest) = rest else {
        return false;
    };
    let digits: String = rest
        .chars()
        .take_while(|character| character.is_ascii_digit())
        .collect();
    digits.parse::<u32>().is_ok_and(|major| major < 3)
}

fn routes_legacy_tool_media(model_id: &str) -> bool {
    let lowered = model_id.to_ascii_lowercase();
    for pattern in ["gemini-2.5", "gemini-2-5"] {
        if let Some(index) = lowered.find(pattern) {
            let rest = &lowered[index + pattern.len()..];
            if rest.is_empty() || rest.starts_with('.') || rest.starts_with('-') {
                return true;
            }
        }
    }
    false
}

fn flush_tool_media(contents: &mut Vec<Value>, pending: &mut Vec<Value>) {
    if pending.is_empty() {
        return;
    }
    let mut parts = vec![json!({"text": "Attached media from tool result:"})];
    parts.append(pending);
    contents.push(json!({"role": "user", "parts": parts}));
}

fn lower_media(image: &ImagePart) -> Result<Value, ProviderError> {
    let inline_required = || {
        invalid_request(
            "Gemini requires inline media (bytes or base64); url sources must be materialized first",
        )
    };
    let mime = crate::image_effective_mime(image)
        .filter(|mime| !mime.trim().is_empty())
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let mime_lower = mime.to_ascii_lowercase();
    if let Some(url) = crate::image_remote_url(image) {
        let lower_url = url.to_ascii_lowercase();
        // Gemini forwards HTTP(S) video URLs directly and addresses Google
        // file references (`gs://`) as `fileData`; all other URL sources must
        // be materialized inline first (upstream `mediaPart`).
        let remote_video = mime_lower.starts_with("video/")
            && (lower_url.starts_with("http://") || lower_url.starts_with("https://"));
        if remote_video || lower_url.starts_with("gs://") {
            return Ok(json!({
                "fileData": {
                    "mimeType": mime,
                    "fileUri": url,
                },
            }));
        }
        return Err(inline_required());
    }
    let Some((_, data)) = crate::image_inline_parts(image) else {
        return Err(inline_required());
    };
    Ok(json!({
        "inlineData": {
            "mimeType": mime,
            "data": data,
        },
    }))
}

pub(crate) fn build_body(input: &RequestBody<'_>) -> Result<Value, ProviderError> {
    let options = parse_native_options(input.native)?;
    let omit_ids = omits_function_call_ids(&input.config.model);
    let legacy_tool_media = routes_legacy_tool_media(&input.config.model);
    let metadata_key = crate::metadata_key(ProviderProtocol::Gemini, input.config);
    let mut contents: Vec<Value> = Vec::new();
    let mut pending_media: Vec<Value> = Vec::new();
    let mut system: Vec<Value> = Vec::new();
    let mut call_names: HashMap<String, String> = HashMap::new();
    for (index, message) in input.messages.iter().enumerate() {
        if message.role != "tool" {
            flush_tool_media(&mut contents, &mut pending_media);
        }
        match message.role.as_str() {
            "system" => {
                let text = message.content.clone().unwrap_or_default();
                if index == 0 {
                    if !text.is_empty() {
                        system.push(json!({"text": text}));
                    }
                    continue;
                }
                let wrapped = crate::wrap_system_update(&text);
                let merge = contents.last().is_some_and(|previous| {
                    previous.get("role").and_then(Value::as_str) == Some("user")
                        && previous
                            .get("parts")
                            .and_then(Value::as_array)
                            .is_some_and(|parts| {
                                !parts
                                    .iter()
                                    .any(|part| part.get("functionResponse").is_some())
                            })
                });
                if merge
                    && let Some(previous) = contents.last_mut()
                    && let Some(parts) = previous.get_mut("parts").and_then(Value::as_array_mut)
                {
                    parts.push(json!({"text": wrapped}));
                } else {
                    contents.push(json!({"role": "user", "parts": [{"text": wrapped}]}));
                }
            }
            "user" => {
                let mut parts = Vec::new();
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
                    parts.push(json!({"text": text}));
                }
                for image in &message.images {
                    parts.push(lower_media(image)?);
                }
                contents.push(json!({"role": "user", "parts": parts}));
            }
            "assistant" => {
                let mut parts = Vec::new();
                for part in &message.reasoning {
                    let mut item = Map::new();
                    item.insert("text".to_string(), json!(part.text));
                    item.insert("thought".to_string(), json!(true));
                    if let Some(signature) = part.thought_signature(input.config, &metadata_key) {
                        item.insert("thoughtSignature".to_string(), json!(signature));
                    }
                    parts.push(Value::Object(item));
                }
                if let Some(text) = message.content.as_deref()
                    && !text.is_empty()
                {
                    let mut item = Map::new();
                    item.insert("text".to_string(), json!(text));
                    if let Some(signature) = message
                        .text_native
                        .as_ref()
                        .and_then(|native| native.thought_signature(input.config, &metadata_key))
                    {
                        item.insert("thoughtSignature".to_string(), json!(signature));
                    }
                    parts.push(Value::Object(item));
                }
                for image in &message.images {
                    let mut lowered = lower_media(image)?;
                    if let Some(object) = lowered.as_object_mut()
                        && let Some(signature) = image.native.as_ref().and_then(|native| {
                            native.thought_signature(input.config, &metadata_key)
                        })
                    {
                        object.insert("thoughtSignature".to_string(), json!(signature));
                    }
                    parts.push(lowered);
                }
                if let Some(calls) = &message.tool_calls {
                    // Parallel Gemini 3 calls may carry one signature on the
                    // first call; unsigned sibling calls stay unsigned after
                    // a signed call, otherwise each gets the bypass sentinel.
                    let mut has_signed_tool_call = false;
                    for call in calls {
                        call_names.insert(call.id.clone(), call.function.name.clone());
                        let raw = call.function.arguments.trim();
                        let args = if raw.is_empty() {
                            json!({})
                        } else {
                            serde_json::from_str::<Value>(raw).unwrap_or_else(|_| json!({}))
                        };
                        let mut function_call = Map::new();
                        if !omit_ids {
                            function_call.insert("id".to_string(), json!(call.id));
                        }
                        function_call.insert("name".to_string(), json!(call.function.name));
                        function_call.insert("args".to_string(), args);
                        let signature = call.native.as_ref().and_then(|native| {
                            native.thought_signature(input.config, &metadata_key)
                        });
                        let mut item = Map::new();
                        item.insert("functionCall".to_string(), Value::Object(function_call));
                        let emitted = match signature {
                            Some(signature) => Some(signature),
                            None if !has_signed_tool_call => Some(SKIP_THOUGHT_SIGNATURE_VALIDATOR),
                            None => None,
                        };
                        if let Some(signature) = emitted {
                            item.insert("thoughtSignature".to_string(), json!(signature));
                        }
                        if signature.is_some() {
                            has_signed_tool_call = true;
                        }
                        parts.push(Value::Object(item));
                    }
                }
                contents.push(json!({"role": "model", "parts": parts}));
            }
            "tool" => {
                let id = message.tool_call_id.clone().unwrap_or_default();
                let name = call_names
                    .get(&id)
                    .cloned()
                    .or_else(|| message.name.clone())
                    .unwrap_or_default();
                let content = message.content.clone().unwrap_or_default();
                let mut function_response = Map::new();
                if !omit_ids {
                    function_response.insert("id".to_string(), json!(id));
                }
                function_response.insert("name".to_string(), json!(name));
                function_response.insert(
                    "response".to_string(),
                    json!({"name": name, "content": content}),
                );
                let mut media: Vec<Value> = Vec::new();
                for image in &message.images {
                    let lowered = lower_media(image)?;
                    // Nested fileData can be accepted without the model seeing
                    // the video, even on newer Gemini models.
                    if legacy_tool_media || lowered.get("fileData").is_some() {
                        pending_media.push(lowered);
                    } else {
                        media.push(lowered);
                    }
                }
                if !media.is_empty() {
                    function_response.insert("parts".to_string(), Value::Array(media));
                }
                let part = json!({"functionResponse": Value::Object(function_response)});
                let merge = contents.last().is_some_and(|previous| {
                    previous.get("role").and_then(Value::as_str) == Some("user")
                        && previous
                            .get("parts")
                            .and_then(Value::as_array)
                            .is_some_and(|parts| {
                                parts
                                    .iter()
                                    .any(|part| part.get("functionResponse").is_some())
                            })
                });
                if merge
                    && let Some(previous) = contents.last_mut()
                    && let Some(parts) = previous.get_mut("parts").and_then(Value::as_array_mut)
                {
                    parts.push(part);
                } else {
                    contents.push(json!({"role": "user", "parts": [part]}));
                }
            }
            _ => {}
        }
    }
    flush_tool_media(&mut contents, &mut pending_media);

    let definitions: Vec<Value> = input
        .tools
        .iter()
        .filter_map(|tool| {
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
                "name": name,
                "description": description,
                "parametersJsonSchema": parameters,
            }))
        })
        .collect();

    let thinking_config = if let Some(mut config) = options.thinking_config {
        if !config.contains_key("includeThoughts") {
            config.insert("includeThoughts".to_string(), json!(true));
        }
        if let Some(budget) = config.get_mut("thinkingBudget") {
            fit_thinking_budget(budget, input.max_output_tokens);
        }
        Some(config)
    } else {
        input
            .effort
            .and_then(normalize_reasoning_effort)
            .map(|effort| {
                let mut config = Map::new();
                config.insert("includeThoughts".to_string(), json!(true));
                config.insert("thinkingLevel".to_string(), json!(effort));
                config
            })
    };

    // Unknown native keys merge under generationConfig; mapped fields win.
    let mut generation = options.extra;
    if let Some(max_tokens) = input.max_output_tokens.or(options.max_tokens) {
        generation.insert("maxOutputTokens".to_string(), json!(max_tokens));
    }
    for (key, value) in [
        ("topP", options.top_p),
        ("topK", options.top_k),
        ("frequencyPenalty", options.frequency_penalty),
        ("presencePenalty", options.presence_penalty),
        ("seed", options.seed),
    ] {
        if let Some(value) = value {
            generation.insert(key.to_string(), value);
        }
    }
    if !options.stop.is_empty() {
        generation.insert("stopSequences".to_string(), json!(options.stop));
    }
    let temperature =
        if input.temperature.fract() == 0.0 && input.temperature.abs() <= 9_007_199_254_740_992.0 {
            json!(input.temperature as i64)
        } else {
            json!(input.temperature)
        };
    generation.insert("temperature".to_string(), temperature);
    if let Some(thinking) = thinking_config {
        generation.insert("thinkingConfig".to_string(), Value::Object(thinking));
    }

    let mut body = Map::new();
    if let Some(cached) = options.cached_content {
        body.insert("cachedContent".to_string(), json!(cached));
    }
    body.insert("contents".to_string(), Value::Array(contents));
    if let Some(settings) = options.safety_settings {
        body.insert("safetySettings".to_string(), Value::Array(settings));
    }
    if let Some(service_tier) = options.service_tier {
        body.insert("serviceTier".to_string(), json!(service_tier));
    }
    if !system.is_empty() {
        body.insert("systemInstruction".to_string(), json!({"parts": system}));
    }
    if !definitions.is_empty() {
        body.insert(
            "tools".to_string(),
            json!([{"functionDeclarations": definitions}]),
        );
        if let Some(tool_choice) = &options.tool_choice {
            body.insert("toolConfig".to_string(), lower_tool_config(tool_choice));
        }
    }
    if !generation.is_empty() {
        body.insert("generationConfig".to_string(), Value::Object(generation));
    }
    Ok(Value::Object(body))
}

fn stream_error(message: impl Into<String>) -> ProviderError {
    ProviderError::Stream {
        message: message.into(),
        retry_after: None,
    }
}

fn content_filtered(reason: &str) -> bool {
    CONTENT_FILTER_REASONS.contains(&reason)
}

fn recoverable_finish(reason: &str) -> bool {
    matches!(
        reason,
        "MALFORMED_RESPONSE" | "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL"
    )
}

fn thought_signature_native(signature: &str) -> Value {
    json!({"thoughtSignature": signature})
}

fn part_signature(part: &Map<String, Value>) -> Result<Option<&str>, ProviderError> {
    match part.get("thoughtSignature") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.is_empty() => Ok(Some(value.as_str())),
        Some(Value::String(_)) => Ok(None),
        Some(_) => Err(stream_error("Invalid gemini stream event")),
    }
}

#[derive(Default)]
pub(crate) struct GeminiStreamParser {
    finish_reason: Option<String>,
    prompt_block_reason: Option<String>,
    usage: Option<Value>,
    continued_usage: Vec<Value>,
    has_tool_calls: bool,
    next_tool_index: usize,
    seen_call_ids: HashSet<String>,
    finished: bool,
    reasoning_open: bool,
    reasoning_signature: Option<String>,
    text_open: bool,
    text_signature: Option<String>,
}

impl GeminiStreamParser {
    /// Reset per-request parser state for a `continuationToken` request.
    pub(crate) fn next_request(&mut self) {
        self.finish_reason = None;
        self.prompt_block_reason = None;
        let usage = self.usage.take().unwrap_or_else(|| json!({}));
        self.continued_usage.push(usage);
    }

    fn end_reasoning(&mut self, events: &mut Vec<ProviderEvent>) {
        if !self.reasoning_open {
            return;
        }
        self.reasoning_open = false;
        let signature = self.reasoning_signature.take();
        events.push(ProviderEvent::ReasoningEnd {
            native: signature.map(|signature| thought_signature_native(&signature)),
            text: None,
        });
    }

    fn end_text(&mut self, events: &mut Vec<ProviderEvent>) {
        if !self.text_open {
            return;
        }
        self.text_open = false;
        let signature = self.text_signature.take();
        events.push(ProviderEvent::TextEnd {
            native: signature.map(|signature| thought_signature_native(&signature)),
            text: None,
        });
    }

    pub(crate) fn parse_event(&mut self, data: &str) -> Result<Vec<ProviderEvent>, ProviderError> {
        let value: Value = serde_json::from_str(data)?;
        let event = value
            .as_object()
            .ok_or_else(|| stream_error("Invalid gemini stream event"))?;
        if let Some(error) = event.get("error").and_then(Value::as_object) {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .filter(|message| !message.is_empty())
                .or_else(|| {
                    error
                        .get("status")
                        .and_then(Value::as_str)
                        .filter(|status| !status.is_empty())
                })
                .unwrap_or("Gemini provider error")
                .to_string();
            return Err(ProviderError::Stream {
                message,
                retry_after: crate::RetryAfter::from_value(&value),
            });
        }
        if let Some(usage) = event.get("usageMetadata").filter(|usage| !usage.is_null()) {
            self.usage = Some(usage.clone());
        }
        if let Some(feedback) = event.get("promptFeedback").and_then(Value::as_object)
            && let Some(reason) = feedback.get("blockReason").and_then(Value::as_str)
        {
            self.prompt_block_reason = Some(reason.to_string());
        }
        let candidate = event
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|candidates| candidates.first())
            .and_then(Value::as_object);
        if let Some(candidate) = candidate {
            if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str)
                && !reason.is_empty()
                && reason != "FINISH_REASON_UNSPECIFIED"
            {
                if reason == "CONTINUATION" {
                    // The transport continues the response with the candidate's
                    // `continuationToken`; the parser reset happens via next_request.
                } else if content_filtered(reason) {
                    // kept for finish mapping as a filter reason
                } else if recoverable_finish(reason) {
                    return Err(stream_error(format!(
                        "stream disconnected before completion: Gemini stopped with {reason}"
                    )));
                } else if matches!(
                    reason,
                    "NO_IMAGE" | "TOO_MANY_TOOL_CALLS" | "MISSING_THOUGHT_SIGNATURE"
                ) {
                    return Err(stream_error(format!("Gemini stopped with {reason}")));
                }
                self.finish_reason = Some(reason.to_string());
            }
            let parts = candidate
                .get("content")
                .and_then(Value::as_object)
                .and_then(|content| content.get("parts"))
                .and_then(Value::as_array);
            let mut events = Vec::new();
            for part in parts.into_iter().flatten() {
                let Some(part) = part.as_object() else {
                    continue;
                };
                if !part.contains_key("text")
                    && !part.contains_key("inlineData")
                    && !part.contains_key("functionCall")
                    && !part.contains_key("functionResponse")
                {
                    continue;
                }
                let signature = part_signature(part)?;
                let has_text = part.contains_key("text");
                let thought = part.get("thought").and_then(Value::as_bool) == Some(true);
                if let Some(signature) = signature {
                    if thought && has_text {
                        self.reasoning_signature = Some(signature.to_string());
                    } else if has_text {
                        self.text_signature = Some(signature.to_string());
                    }
                }
                if let Some(inline) = part.get("inlineData") {
                    let Some(inline) = inline.as_object() else {
                        return Err(stream_error("Invalid gemini stream event"));
                    };
                    let Some(mime_type) = inline.get("mimeType").and_then(Value::as_str) else {
                        return Err(stream_error("Invalid gemini stream event"));
                    };
                    let Some(data) = inline.get("data").and_then(Value::as_str) else {
                        return Err(stream_error("Invalid gemini stream event"));
                    };
                    events.push(ProviderEvent::Media(Box::new(ProviderMedia {
                        mime_type: mime_type.to_string(),
                        data: data.to_string(),
                        native: signature.map(thought_signature_native),
                    })));
                    continue;
                }
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    if text.is_empty() {
                        continue;
                    }
                    if thought {
                        self.end_text(&mut events);
                        if !self.reasoning_open {
                            self.reasoning_open = true;
                            events.push(ProviderEvent::ReasoningStart {
                                native: signature.map(thought_signature_native),
                            });
                        }
                        events.push(ProviderEvent::Reasoning(text.to_string()));
                    } else {
                        self.end_reasoning(&mut events);
                        let native = self
                            .text_signature
                            .take()
                            .map(|signature| thought_signature_native(&signature));
                        if !self.text_open {
                            self.text_open = true;
                            events.push(ProviderEvent::TextStart { native });
                        } else if let Some(native) = native {
                            events.push(ProviderEvent::TextMeta { native });
                        }
                        events.push(ProviderEvent::Text(text.to_string()));
                    }
                    continue;
                }
                if let Some(call) = part.get("functionCall").and_then(Value::as_object) {
                    let name = call
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let supplied = call
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(str::to_string);
                    let duplicate = supplied
                        .as_ref()
                        .is_some_and(|id| self.seen_call_ids.contains(id));
                    let id = match supplied {
                        Some(id) if !duplicate => {
                            self.seen_call_ids.insert(id.clone());
                            id
                        }
                        _ => format!("tool_{}", uuid::Uuid::new_v4().simple()),
                    };
                    let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                    let index = self.next_tool_index;
                    self.next_tool_index += 1;
                    self.has_tool_calls = true;
                    self.end_reasoning(&mut events);
                    self.end_text(&mut events);
                    events.push(ProviderEvent::ToolCall {
                        index,
                        id: Some(id),
                        name: Some(name),
                        arguments: Some(js_json(&args)),
                        provider_executed: false,
                    });
                    if let Some(signature) = signature {
                        events.push(ProviderEvent::ToolCallMeta {
                            index,
                            native: thought_signature_native(signature),
                        });
                    }
                    continue;
                }
                if part.get("functionResponse").is_some()
                    || (part.contains_key("text")
                        && !part.get("text").is_some_and(Value::is_string))
                {
                    return Err(stream_error("Invalid gemini stream event"));
                }
            }
            return Ok(events);
        }
        Ok(Vec::new())
    }

    pub(crate) fn finish(&mut self) -> Vec<ProviderEvent> {
        if self.finished {
            return Vec::new();
        }
        if self.finish_reason.is_none()
            && self.prompt_block_reason.is_none()
            && self.usage.is_none()
            && self.continued_usage.is_empty()
        {
            return Vec::new();
        }
        self.finished = true;
        let mut events = Vec::new();
        self.end_reasoning(&mut events);
        self.end_text(&mut events);
        if !self.continued_usage.is_empty() {
            let mut requests = std::mem::take(&mut self.continued_usage);
            requests.push(self.usage.take().unwrap_or_else(|| json!({})));
            events.push(ProviderEvent::Usage(parse_continued_usage(&requests)));
        } else if let Some(usage) = self.usage.take() {
            events.push(ProviderEvent::Usage(parse_usage(&usage)));
        }
        let finish = if let Some(reason) = &self.finish_reason {
            if reason == "STOP" {
                if self.has_tool_calls {
                    Some("tool-calls".to_string())
                } else {
                    Some("STOP".to_string())
                }
            } else {
                Some(reason.clone())
            }
        } else if let Some(block) = &self.prompt_block_reason {
            if content_filtered(block) {
                Some(block.clone())
            } else {
                Some("content-filter".to_string())
            }
        } else if self.has_tool_calls {
            Some("tool-calls".to_string())
        } else {
            None
        };
        events.push(ProviderEvent::Done {
            finish_reason: finish,
        });
        events
    }
}

fn parse_usage(usage: &Value) -> Usage {
    let prompt = usage
        .get("promptTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let tool_prompt = usage
        .get("toolUsePromptTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let input_tokens = prompt.saturating_add(tool_prompt);
    let cached = usage
        .get("cachedContentTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(input_tokens);
    let visible = usage.get("candidatesTokenCount").and_then(Value::as_u64);
    let thoughts = usage
        .get("thoughtsTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = visible
        .map(|visible| visible.saturating_add(thoughts))
        .unwrap_or(0);
    let total_tokens = usage
        .get("totalTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(input_tokens.saturating_add(output_tokens));
    let provider_cost = crate::usage_provider_cost(usage);
    Usage {
        context_tokens: None,
        input_tokens,
        cached_tokens: cached,
        cache_write_tokens: 0,
        output_tokens,
        reasoning_tokens: thoughts,
        total_tokens,
        cost: provider_cost.unwrap_or(0.0),
        cost_from_provider: provider_cost.is_some(),
        cache_ttl: crate::usage_cache_ttl(usage),
    }
}

fn parse_continued_usage(requests: &[Value]) -> Usage {
    let first = requests.first().cloned().unwrap_or(Value::Null);
    let first_tokens = |key: &str| first.get(key).and_then(Value::as_u64).unwrap_or(0);
    let sum = |key: &str| -> u64 {
        requests
            .iter()
            .map(|request| request.get(key).and_then(Value::as_u64).unwrap_or(0))
            .sum()
    };
    let input_tokens =
        first_tokens("promptTokenCount").saturating_add(first_tokens("toolUsePromptTokenCount"));
    let cached = first_tokens("cachedContentTokenCount").min(input_tokens);
    let visible = sum("candidatesTokenCount");
    let thoughts = sum("thoughtsTokenCount");
    let output_tokens = visible.saturating_add(thoughts);
    let reported: Vec<f64> = requests
        .iter()
        .filter_map(crate::usage_provider_cost)
        .collect();
    let cost = reported.iter().sum::<f64>();
    Usage {
        context_tokens: None,
        input_tokens,
        cached_tokens: cached,
        cache_write_tokens: 0,
        output_tokens,
        reasoning_tokens: thoughts,
        total_tokens: input_tokens.saturating_add(output_tokens),
        cost,
        cost_from_provider: !reported.is_empty(),
        cache_ttl: None,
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
            base_url: "https://generativelanguage.googleapis.com/v1beta".to_string(),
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

    #[test]
    fn lowers_messages_tools_and_generation_config() {
        let config = test_config("google", "gemini-2.5-flash");
        let messages = vec![
            ChatMessage::system("Base system."),
            ChatMessage::user("Hello"),
            ChatMessage::assistant_tool_calls(
                Some("Checking".to_string()),
                vec![ToolCall::function(
                    "call.1",
                    "read",
                    r#"{"file_path":"a.txt"}"#,
                )],
            ),
            ChatMessage::tool("call.1", "file contents"),
            ChatMessage::system("Late update & <tag>"),
            ChatMessage::user("Next"),
        ];
        let tools = vec![read_tool()];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &tools,
            temperature: 0.2,
            effort: Some("high"),
            max_output_tokens: Some(2048),
            native: None,
        })
        .unwrap();
        assert_eq!(
            body,
            json!({
                "contents": [
                    {"role": "user", "parts": [{"text": "Hello"}]},
                    {"role": "model", "parts": [
                        {"text": "Checking"},
                        {
                            "functionCall": {
                                "name": "read",
                                "args": {"file_path": "a.txt"},
                            },
                            "thoughtSignature": "skip_thought_signature_validator",
                        },
                    ]},
                    {"role": "user", "parts": [
                        {
                            "functionResponse": {
                                "name": "read",
                                "response": {"name": "read", "content": "file contents"},
                            },
                        },
                    ]},
                    {"role": "user", "parts": [
                        {"text": "<system-update>\nLate update &amp; &lt;tag&gt;\n</system-update>"},
                    ]},
                    {"role": "user", "parts": [{"text": "Next"}]},
                ],
                "systemInstruction": {"parts": [{"text": "Base system."}]},
                "tools": [{
                    "functionDeclarations": [{
                        "name": "read",
                        "description": "Read a file",
                        "parametersJsonSchema": {
                            "type": "object",
                            "properties": {"file_path": {"type": "string"}},
                            "required": ["file_path"],
                        },
                    }],
                }],
                "generationConfig": {
                    "maxOutputTokens": 2048,
                    "temperature": 0.2,
                    "thinkingConfig": {"includeThoughts": true, "thinkingLevel": "high"},
                },
            })
        );

        let config = test_config("google", "gemini-3-pro");
        let messages = vec![
            ChatMessage::assistant_tool_calls(
                None,
                vec![ToolCall::function("call.1", "read", "{}")],
            ),
            ChatMessage::tool("call.1", "ok"),
        ];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
            native: None,
        })
        .unwrap();
        assert_eq!(
            body["contents"][0]["parts"][0]["functionCall"]["id"],
            json!("call.1")
        );
        assert_eq!(
            body["contents"][1]["parts"][0]["functionResponse"]["id"],
            json!("call.1")
        );
    }

    #[test]
    fn lowers_inline_media_and_rejects_unmaterialized_urls() {
        let config = test_config("google", "gemini-3-pro");
        let messages = vec![ChatMessage::user_with_images(
            "look",
            vec![ImagePart {
                url: "data:image/png;base64,AAAA".to_string(),
                note: "screen".to_string(),
                mime_type: None,
                native: None,
            }],
        )];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
            native: None,
        })
        .unwrap();
        assert_eq!(
            body["contents"],
            json!([{
                "role": "user",
                "parts": [
                    {"text": "look\n- screen"},
                    {"inlineData": {"mimeType": "image/png", "data": "AAAA"}},
                ],
            }])
        );
        let messages = vec![ChatMessage::user_with_images(
            "look",
            vec![ImagePart {
                url: "https://example.test/x.png".to_string(),
                note: String::new(),
                mime_type: None,
                native: None,
            }],
        )];
        let error = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
            native: None,
        })
        .unwrap_err();
        assert!(
            matches!(error, ProviderError::HttpStatus { status: 400, ref body, .. } if body.contains("Gemini requires inline media")),
            "{error}"
        );
    }

    #[test]
    fn stream_parser_maps_errors_and_finish_reasons() {
        let mut parser = GeminiStreamParser::default();
        let error = parser
            .parse_event(
                r#"{"error":{"code":429,"message":"quota","status":"RESOURCE_EXHAUSTED"}}"#,
            )
            .unwrap_err();
        assert!(
            matches!(error, ProviderError::Stream { ref message, .. } if message == "quota"),
            "{error}"
        );
        let malformed = parser
            .parse_event(r#"{"candidates":[{"finishReason":"MALFORMED_FUNCTION_CALL"}]}"#)
            .unwrap_err();
        assert!(
            matches!(malformed, ProviderError::Stream { ref message, .. } if message.contains("MALFORMED_FUNCTION_CALL")),
            "{malformed}"
        );
        let mut parser = GeminiStreamParser::default();
        let events = parser
            .parse_event(
                r#"{"candidates":[{"finishReason":"MAX_TOKENS"}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":4,"thoughtsTokenCount":1,"totalTokenCount":15}}"#,
            )
            .unwrap();
        assert!(events.is_empty());
        let finished = parser.finish();
        assert!(matches!(
            &finished[0],
            ProviderEvent::Usage(usage)
                if usage.input_tokens == 10
                    && usage.output_tokens == 5
                    && usage.reasoning_tokens == 1
                    && usage.total_tokens == 15
        ));
        assert!(matches!(
            &finished[1],
            ProviderEvent::Done { finish_reason: Some(reason) } if reason == "MAX_TOKENS"
        ));
        assert!(parser.finish().is_empty());
        assert!(!accepts_sse_frame("message", "[DONE]"));
        assert!(!accepts_sse_frame("message", "null"));
        assert!(!accepts_sse_frame("message", ""));
        assert!(accepts_sse_frame("message", "{}"));
    }

    #[tokio::test]
    async fn gemini_http_request_and_stream_events_match_upstream() {
        let sse = concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"think\",\"thought\":true}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hi\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_1\",\"name\":\"read\",\"args\":{\"path\":\"a.txt\"}},\"thoughtSignature\":\"sig\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":10,\"toolUsePromptTokenCount\":2,\"cachedContentTokenCount\":3,\"candidatesTokenCount\":4,\"thoughtsTokenCount\":1,\"totalTokenCount\":17}}\n\n",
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
            mode: "google".to_string(),
            base_url: format!("http://{address}/v1beta"),
            api_key: "test-key".to_string(),
            model: "gemini-3-pro".to_string(),
        })
        .unwrap()
        .with_protocol(ProviderProtocol::Gemini);
        let tools = vec![read_tool()];
        let session = ProviderSession {
            session_id: "session-1",
            affinity: "affinity-1",
            reasoning_effort: Some("high"),
            max_tokens: None,
            text_verbosity: Some("low"),
            native: None,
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
        assert_eq!(
            path,
            "/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse"
        );
        let header = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(header("x-goog-api-key"), Some("test-key"));
        assert_eq!(header("authorization"), None);
        assert_eq!(body["contents"][0]["role"], json!("user"));
        assert_eq!(
            body["systemInstruction"],
            json!({"parts": [{"text": "Base."}]})
        );
        assert_eq!(body["generationConfig"]["temperature"], json!(0.2));
        assert_eq!(
            body["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts": true, "thinkingLevel": "high"})
        );
        assert!(body["generationConfig"].get("maxOutputTokens").is_none());
        assert_eq!(
            body["tools"][0]["functionDeclarations"][0]["name"],
            json!("read")
        );
        assert_eq!(
            body["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"]["required"],
            json!(["path"])
        );

        assert!(matches!(
            &events[0],
            ProviderEvent::ReasoningStart { native: None }
        ));
        assert!(matches!(&events[1], ProviderEvent::Reasoning(text) if text == "think"));
        assert!(matches!(
            &events[2],
            ProviderEvent::ReasoningEnd {
                native: None,
                text: None
            }
        ));
        assert!(matches!(
            &events[3],
            ProviderEvent::TextStart { native: None }
        ));
        assert!(matches!(&events[4], ProviderEvent::Text(text) if text == "Hi"));
        assert!(matches!(
            &events[5],
            ProviderEvent::TextEnd {
                native: None,
                text: None
            }
        ));
        assert!(matches!(
            &events[6],
            ProviderEvent::ToolCall {
                index: 0,
                id: Some(id),
                name: Some(name),
                arguments: Some(arguments),
                provider_executed: false,
            } if id == "call_1" && name == "read" && arguments == "{\"path\":\"a.txt\"}"
        ));
        assert!(matches!(
            &events[7],
            ProviderEvent::ToolCallMeta { index: 0, native }
                if native == &json!({"thoughtSignature": "sig"})
        ));
        assert!(matches!(
            &events[8],
            ProviderEvent::Usage(usage)
                if usage.input_tokens == 12
                    && usage.cached_tokens == 3
                    && usage.output_tokens == 5
                    && usage.reasoning_tokens == 1
                    && usage.total_tokens == 17
        ));
        assert!(matches!(
            &events[9],
            ProviderEvent::Done { finish_reason: Some(reason) } if reason == "tool-calls"
        ));
        assert_eq!(events.len(), 10);
    }
    #[test]
    fn lowers_thought_signatures_and_gemini3_call_sentinels() {
        let config = test_config("google", "gemini-3-pro");
        let signed_call = ToolCall::function("tool_0", "lookup", r#"{"query":"weather"}"#)
            .with_native(Some(crate::NativeContent::new(
                json!({"thoughtSignature": "parallel_signature"}),
                "google",
                "gemini-3-pro",
                "google",
            )));
        let messages = vec![
            ChatMessage::assistant_tool_calls(
                Some("Working.".to_string()),
                vec![
                    signed_call,
                    ToolCall::function("tool_1", "lookup", r#"{"query":"news"}"#),
                    ToolCall::function("tool_2", "lookup", r#"{"query":"sports"}"#),
                ],
            )
            .with_reasoning(vec![
                crate::ReasoningPart::new("plan")
                    .with_native(json!({"thoughtSignature": "thought_sig"}))
                    .with_scope("google", "gemini-3-pro", "google"),
            ])
            .with_text_native(Some(crate::NativeContent::new(
                json!({"thoughtSignature": "text_sig"}),
                "google",
                "gemini-3-pro",
                "google",
            ))),
        ];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
            native: None,
        })
        .unwrap();
        assert_eq!(
            body["contents"][0],
            json!({
                "role": "model",
                "parts": [
                    {"text": "plan", "thought": true, "thoughtSignature": "thought_sig"},
                    {"text": "Working.", "thoughtSignature": "text_sig"},
                    {
                        "functionCall": {
                            "id": "tool_0",
                            "name": "lookup",
                            "args": {"query": "weather"},
                        },
                        "thoughtSignature": "parallel_signature",
                    },
                    {
                        "functionCall": {
                            "id": "tool_1",
                            "name": "lookup",
                            "args": {"query": "news"},
                        },
                    },
                    {
                        "functionCall": {
                            "id": "tool_2",
                            "name": "lookup",
                            "args": {"query": "sports"},
                        },
                    },
                ],
            })
        );

        // Unsigned batches give every call the bypass sentinel.
        let messages = vec![ChatMessage::assistant_tool_calls(
            None,
            vec![
                ToolCall::function("tool_0", "lookup", r#"{"query":"weather"}"#),
                ToolCall::function("tool_1", "lookup", r#"{"query":"news"}"#),
            ],
        )];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
            native: None,
        })
        .unwrap();
        assert_eq!(
            body["contents"][0]["parts"],
            json!([
                {
                    "functionCall": {
                        "id": "tool_0",
                        "name": "lookup",
                        "args": {"query": "weather"},
                    },
                    "thoughtSignature": "skip_thought_signature_validator",
                },
                {
                    "functionCall": {
                        "id": "tool_1",
                        "name": "lookup",
                        "args": {"query": "news"},
                    },
                    "thoughtSignature": "skip_thought_signature_validator",
                },
            ])
        );

        // Signatures from another route/model are not replayed; the call
        // becomes an unsigned first call and receives the sentinel.
        let messages = vec![ChatMessage::assistant_tool_calls(
            None,
            vec![
                ToolCall::function("tool_0", "lookup", "{}").with_native(Some(
                    crate::NativeContent::new(
                        json!({"thoughtSignature": "wrong_route"}),
                        "anthropic",
                        "claude-opus-5",
                        "google",
                    ),
                )),
                ToolCall::function("tool_1", "lookup", "{}"),
            ],
        )];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
            native: None,
        })
        .unwrap();
        assert_eq!(
            body["contents"][0]["parts"][0]["thoughtSignature"],
            json!("skip_thought_signature_validator")
        );
        assert_eq!(
            body["contents"][0]["parts"][1]["thoughtSignature"],
            json!("skip_thought_signature_validator")
        );
    }

    #[test]
    fn stream_parser_preserves_thought_signatures_per_part() {
        let mut parser = GeminiStreamParser::default();
        let frame = json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [
                        {"text": "thinking", "thought": true},
                        {"text": "", "thought": true, "thoughtSignature": "thought_sig"},
                        {
                            "functionCall": {
                                "id": "provider_call",
                                "name": "lookup",
                                "args": {"query": "weather"},
                            },
                            "thoughtSignature": "tool_sig",
                        },
                    ],
                },
                "finishReason": "STOP",
            }],
        });
        let events = parser.parse_event(&frame.to_string()).unwrap();
        assert_eq!(
            events,
            vec![
                ProviderEvent::ReasoningStart { native: None },
                ProviderEvent::Reasoning("thinking".to_string()),
                ProviderEvent::ReasoningEnd {
                    native: Some(json!({"thoughtSignature": "thought_sig"})),
                    text: None,
                },
                ProviderEvent::ToolCall {
                    index: 0,
                    id: Some("provider_call".to_string()),
                    name: Some("lookup".to_string()),
                    arguments: Some("{\"query\":\"weather\"}".to_string()),
                    provider_executed: false,
                },
                ProviderEvent::ToolCallMeta {
                    index: 0,
                    native: json!({"thoughtSignature": "tool_sig"}),
                },
            ]
        );
        let finished = parser.finish();
        assert!(matches!(
            &finished[0],
            ProviderEvent::Done { finish_reason: Some(reason) } if reason == "tool-calls"
        ));
    }

    #[test]
    fn stream_parser_preserves_visible_text_signatures_and_tail_signature() {
        let mut parser = GeminiStreamParser::default();
        let visible = json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [{"text": "All done.", "thoughtSignature": "text_sig"}],
                },
                "finishReason": "STOP",
            }],
        });
        let events = parser.parse_event(&visible.to_string()).unwrap();
        assert_eq!(
            events,
            vec![
                ProviderEvent::TextStart {
                    native: Some(json!({"thoughtSignature": "text_sig"})),
                },
                ProviderEvent::Text("All done.".to_string()),
            ]
        );
        let finished = parser.finish();
        assert!(matches!(
            &finished[0],
            ProviderEvent::TextEnd {
                native: None,
                text: None
            }
        ));
        assert!(matches!(
            &finished[1],
            ProviderEvent::Done { finish_reason: Some(reason) } if reason == "STOP"
        ));

        let mut parser = GeminiStreamParser::default();
        let tail = json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [
                        {"text": "Working."},
                        {"text": "", "thoughtSignature": "tail_sig"},
                    ],
                },
                "finishReason": "STOP",
            }],
        });
        let events = parser.parse_event(&tail.to_string()).unwrap();
        assert_eq!(
            events,
            vec![
                ProviderEvent::TextStart { native: None },
                ProviderEvent::Text("Working.".to_string()),
            ]
        );
        let finished = parser.finish();
        assert_eq!(
            finished[0],
            ProviderEvent::TextEnd {
                native: Some(json!({"thoughtSignature": "tail_sig"})),
                text: None,
            }
        );
    }

    #[test]
    fn stream_parser_assigns_signatures_to_separated_reasoning_and_text_blocks() {
        let mut parser = GeminiStreamParser::default();
        let chunks = [
            json!({"candidates":[{"content":{"role":"model","parts":[
                {"text":"A","thought":true,"thoughtSignature":"reasoning_sig_a"}
            ]}}]}),
            json!({"candidates":[{"content":{"role":"model","parts":[
                {"text":"X","thoughtSignature":"text_sig_x"}
            ]}}]}),
            json!({"candidates":[{"content":{"role":"model","parts":[
                {"text":"B","thought":true,"thoughtSignature":"reasoning_sig_b"}
            ]}}]}),
            json!({"candidates":[{"content":{"role":"model","parts":[
                {"text":"Y","thoughtSignature":"text_sig_y"}
            ]},"finishReason":"STOP"}]}),
        ];
        let mut events = Vec::new();
        for chunk in chunks {
            events.extend(parser.parse_event(&chunk.to_string()).unwrap());
        }
        events.extend(parser.finish());
        assert_eq!(
            events,
            vec![
                ProviderEvent::ReasoningStart {
                    native: Some(json!({"thoughtSignature": "reasoning_sig_a"})),
                },
                ProviderEvent::Reasoning("A".to_string()),
                ProviderEvent::ReasoningEnd {
                    native: Some(json!({"thoughtSignature": "reasoning_sig_a"})),
                    text: None,
                },
                ProviderEvent::TextStart {
                    native: Some(json!({"thoughtSignature": "text_sig_x"})),
                },
                ProviderEvent::Text("X".to_string()),
                ProviderEvent::TextEnd {
                    native: None,
                    text: None
                },
                ProviderEvent::ReasoningStart {
                    native: Some(json!({"thoughtSignature": "reasoning_sig_b"})),
                },
                ProviderEvent::Reasoning("B".to_string()),
                ProviderEvent::ReasoningEnd {
                    native: Some(json!({"thoughtSignature": "reasoning_sig_b"})),
                    text: None,
                },
                ProviderEvent::TextStart {
                    native: Some(json!({"thoughtSignature": "text_sig_y"})),
                },
                ProviderEvent::Text("Y".to_string()),
                ProviderEvent::TextEnd {
                    native: None,
                    text: None
                },
                ProviderEvent::Done {
                    finish_reason: Some("STOP".to_string()),
                },
            ]
        );
    }

    #[test]
    fn lowers_native_generation_options_and_thinking_budget() {
        let config = test_config("google", "gemini-3-pro");
        let native = json!({
            "cachedContent": "cachedContents/example",
            "safetySettings": [{"category": "HARM_CATEGORY_HATE_SPEECH", "threshold": "BLOCK_ONLY_HIGH"}],
            "serviceTier": "priority",
            "thinkingConfig": {"thinkingBudget": 0, "includeThoughts": false, "thinkingLevel": "high"},
            "topK": 12,
            "seed": 42
        });
        let body = build_body(&RequestBody {
            config: &config,
            messages: &[ChatMessage::user("hi")],
            tools: &[],
            temperature: 0.2,
            effort: None,
            max_output_tokens: Some(20),
            native: Some(&native),
        })
        .unwrap();
        assert_eq!(body["cachedContent"], json!("cachedContents/example"));
        assert_eq!(
            body["safetySettings"],
            json!([{"category": "HARM_CATEGORY_HATE_SPEECH", "threshold": "BLOCK_ONLY_HIGH"}])
        );
        assert_eq!(body["serviceTier"], json!("priority"));
        assert_eq!(
            body["generationConfig"],
            json!({
                "topK": 12,
                "seed": 42,
                "maxOutputTokens": 20,
                "temperature": 0.2,
                "thinkingConfig": {
                    "thinkingBudget": 0,
                    "includeThoughts": false,
                    "thinkingLevel": "high"
                }
            })
        );

        let filtered = build_body(&RequestBody {
            config: &config,
            messages: &[ChatMessage::user("hi")],
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
            native: Some(
                &json!({"thinkingConfig": {"thinkingBudget": "invalid", "includeThoughts": false}}),
            ),
        })
        .unwrap();
        assert_eq!(
            filtered["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts": false})
        );
        let defaulted = build_body(&RequestBody {
            config: &config,
            messages: &[ChatMessage::user("hi")],
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
            native: Some(&json!({"thinkingConfig": {"thinkingLevel": "high"}})),
        })
        .unwrap();
        assert_eq!(
            defaulted["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts": true, "thinkingLevel": "high"})
        );
        let empty_safety = build_body(&RequestBody {
            config: &config,
            messages: &[ChatMessage::user("hi")],
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
            native: Some(&json!({"safetySettings": []})),
        })
        .unwrap();
        assert_eq!(empty_safety["safetySettings"], json!([]));
        let ignored = build_body(&RequestBody {
            config: &config,
            messages: &[ChatMessage::user("hi")],
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
            native: Some(&json!({
                "serviceTier": 1,
                "safetySettings": [{"category": 1}],
                "thinkingConfig": "invalid"
            })),
        })
        .unwrap();
        assert!(ignored.get("serviceTier").is_none());
        assert!(ignored.get("safetySettings").is_none());
        assert!(ignored["generationConfig"].get("thinkingConfig").is_none());

        let budget = |value: f64, max_tokens: u64| {
            let number = if value.fract() == 0.0 {
                json!(value as i64)
            } else {
                json!(value)
            };
            let native = json!({"thinkingConfig": {"thinkingBudget": number}});
            let body = build_body(&RequestBody {
                config: &config,
                messages: &[ChatMessage::user("hi")],
                tools: &[],
                temperature: 0.0,
                effort: None,
                max_output_tokens: Some(max_tokens),
                native: Some(&native),
            })
            .unwrap();
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"].clone()
        };
        assert_eq!(budget(32_768.0, 32_000), json!(16_000));
        assert_eq!(budget(8_000.0, 32_000), json!(8_000));
        assert_eq!(budget(-1.0, 32_000), json!(-1));
        assert_eq!(budget(8_192.0, 1_000), json!(512));
    }

    #[derive(Clone)]
    enum MockResponse {
        Sse(Vec<Value>),
        Dropped(Vec<Value>),
    }

    fn sse_payload(events: &[Value]) -> String {
        events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect()
    }

    async fn spawn_gemini_server(responses: Vec<MockResponse>) -> (String, Arc<Mutex<Vec<Value>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = captured.clone();
        tokio::spawn(async move {
            for response in responses {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                let separator = [13u8, 10u8, 13, 10];
                let body = loop {
                    let Ok(read) = socket.read(&mut chunk).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    let Some(position) = buffer
                        .windows(separator.len())
                        .position(|window| window == separator)
                    else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buffer[..position]);
                    let length = head
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if buffer.len() >= position + separator.len() + length {
                        let body = &buffer
                            [position + separator.len()..position + separator.len() + length];
                        break serde_json::from_slice::<Value>(body).unwrap_or(Value::Null);
                    }
                };
                seen.lock().unwrap().push(body);
                let (payload, dropped) = match response {
                    MockResponse::Sse(events) => (sse_payload(&events), false),
                    MockResponse::Dropped(events) => (sse_payload(&events), true),
                };
                let mut reply = Vec::new();
                reply.extend_from_slice(b"HTTP/1.1 200 OK\r\n");
                reply.extend_from_slice(b"Content-Type: text/event-stream\r\n");
                reply.extend_from_slice(b"Connection: close\r\n");
                let length = if dropped {
                    payload.len() + 100
                } else {
                    payload.len()
                };
                reply.extend_from_slice(format!("Content-Length: {length}\r\n\r\n").as_bytes());
                reply.extend_from_slice(payload.as_bytes());
                let _ = socket.write_all(&reply).await;
                let _ = socket.shutdown().await;
            }
        });
        (format!("http://{address}/v1beta"), captured)
    }

    async fn collect_gemini_events(base_url: &str) -> Result<Vec<ProviderEvent>, ProviderError> {
        let provider = Provider::new(ProviderConfig {
            mode: "google".to_string(),
            base_url: base_url.to_string(),
            api_key: "test-key".to_string(),
            model: "gemini-3-pro".to_string(),
        })
        .unwrap()
        .with_protocol(ProviderProtocol::Gemini);
        let mut stream = provider
            .stream_chat(&[ChatMessage::user("Count.")], &[], 0.0)
            .await?;
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            events.push(event?);
        }
        Ok(events)
    }

    fn text_response(text: &str, extra: Value) -> Value {
        let mut candidate = json!({
            "content": {"role": "model", "parts": [{"text": text}]}
        });
        if let Some(extra) = extra.as_object() {
            for (key, value) in extra {
                candidate[key] = value.clone();
            }
        }
        json!({"candidates": [candidate]})
    }

    fn continuation_response(token: Option<&str>) -> Value {
        let mut candidate = json!({
            "content": {"role": "model", "parts": [{"text": ""}]},
            "finishReason": "CONTINUATION"
        });
        if let Some(token) = token {
            candidate["continuationToken"] = json!(token);
        }
        json!({"candidates": [candidate]})
    }

    #[tokio::test]
    async fn gemini_continuation_stitches_text_and_resends_tokens() {
        let responses = vec![
            MockResponse::Sse(vec![
                json!({"candidates":[{"content":{"role":"model","parts":[{"text":"plan","thought":true,"thoughtSignature":"sig_1"}]}}]}),
                text_response("THIRTEEN THOUSAND TWO", json!({})),
                continuation_response(Some("token-1")),
            ]),
            MockResponse::Sse(vec![
                text_response(" HUNDRED SEVEN", json!({})),
                text_response("TY-TWO", json!({"continuationToken": "checkpoint"})),
                continuation_response(Some("token-2")),
            ]),
            MockResponse::Sse(vec![text_response(
                " DONE",
                json!({"finishReason": "STOP"}),
            )]),
        ];
        let (base_url, bodies) = spawn_gemini_server(responses).await;
        let events = collect_gemini_events(&base_url).await.unwrap();
        let text: String = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "THIRTEEN THOUSAND TWO HUNDRED SEVENTY-TWO DONE");
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, ProviderEvent::TextStart { .. }))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, ProviderEvent::TextEnd { .. }))
                .count(),
            1
        );
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::ReasoningEnd { native: Some(native), .. }
                if native == &json!({"thoughtSignature": "sig_1"})
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::Done { finish_reason: Some(reason) } if reason == "STOP"
        )));
        let bodies = bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 3, "{bodies:?}");
        assert!(bodies[0].get("continuationToken").is_none());
        let mut first_with_token = bodies[0].clone();
        first_with_token["continuationToken"] = json!("token-1");
        assert_eq!(bodies[1], first_with_token);
        let mut second_with_token = bodies[0].clone();
        second_with_token["continuationToken"] = json!("token-2");
        assert_eq!(bodies[2], second_with_token);
    }

    #[tokio::test]
    async fn gemini_continuation_combines_usage_across_requests() {
        let usage = [
            json!({"promptTokenCount": 142, "toolUsePromptTokenCount": 5, "candidatesTokenCount": 32768, "totalTokenCount": 32915}),
            json!({"promptTokenCount": 32910, "candidatesTokenCount": 32768, "totalTokenCount": 65678}),
            json!({"promptTokenCount": 65678, "cachedContentTokenCount": 32911, "candidatesTokenCount": 32768, "totalTokenCount": 98446}),
            json!({"promptTokenCount": 98446, "cachedContentTokenCount": 65679, "toolUsePromptTokenCount": 7, "candidatesTokenCount": 7257, "totalTokenCount": 105710}),
        ];
        let responses = vec![
            MockResponse::Sse(vec![
                json!({
                    "candidates": [{"content": {"role": "model", "parts": [{"text": "a"}]}}],
                    "usageMetadata": {"promptTokenCount": 120, "candidatesTokenCount": 10, "totalTokenCount": 130}
                }),
                json!({
                    "candidates": [{"content": {"role": "model", "parts": [{"text": ""}]}, "finishReason": "CONTINUATION", "continuationToken": "token-1"}],
                    "usageMetadata": usage[0]
                }),
            ]),
            MockResponse::Sse(vec![json!({
                "candidates": [{"content": {"role": "model", "parts": [{"text": ""}]}, "finishReason": "CONTINUATION", "continuationToken": "token-2"}],
                "usageMetadata": usage[1]
            })]),
            MockResponse::Sse(vec![json!({
                "candidates": [{"content": {"role": "model", "parts": [{"text": ""}]}, "finishReason": "CONTINUATION", "continuationToken": "token-3"}],
                "usageMetadata": usage[2]
            })]),
            MockResponse::Sse(vec![json!({
                "candidates": [{"content": {"role": "model", "parts": [{"text": "b"}]}, "finishReason": "STOP"}],
                "usageMetadata": usage[3]
            })]),
        ];
        let (base_url, bodies) = spawn_gemini_server(responses).await;
        let events = collect_gemini_events(&base_url).await.unwrap();
        let usage = events
            .iter()
            .find_map(|event| match event {
                ProviderEvent::Usage(usage) => Some(usage.clone()),
                _ => None,
            })
            .expect("usage");
        assert_eq!(usage.input_tokens, 147);
        assert_eq!(usage.cached_tokens, 0);
        assert_eq!(usage.output_tokens, 105561);
        assert_eq!(usage.reasoning_tokens, 0);
        assert_eq!(usage.total_tokens, 105708);
        assert_eq!(bodies.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn gemini_continuation_resumes_at_checkpoint_and_after_drop() {
        let responses = vec![
            MockResponse::Sse(vec![
                text_response("THIRTEEN", json!({})),
                text_response(" THOUSAND", json!({"continuationToken": "checkpoint-1"})),
            ]),
            MockResponse::Sse(vec![text_response(" TWO", json!({"finishReason": "STOP"}))]),
        ];
        let (base_url, bodies) = spawn_gemini_server(responses).await;
        let events = collect_gemini_events(&base_url).await.unwrap();
        let text: String = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "THIRTEEN THOUSAND TWO");
        let bodies = bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2);
        let mut expected = bodies[0].clone();
        expected["continuationToken"] = json!("checkpoint-1");
        assert_eq!(bodies[1], expected);

        let responses = vec![
            MockResponse::Dropped(vec![
                text_response("THIRTEEN", json!({})),
                text_response(" THOUSAND", json!({"continuationToken": "checkpoint-1"})),
            ]),
            MockResponse::Sse(vec![text_response(" TWO", json!({"finishReason": "STOP"}))]),
        ];
        let (base_url, bodies) = spawn_gemini_server(responses).await;
        let events = collect_gemini_events(&base_url).await.unwrap();
        let text: String = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "THIRTEEN THOUSAND TWO");
        let bodies = bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2);
        let mut expected = bodies[0].clone();
        expected["continuationToken"] = json!("checkpoint-1");
        assert_eq!(bodies[1], expected);

        let responses = vec![MockResponse::Dropped(vec![text_response(
            "Partial",
            json!({}),
        )])];
        let (base_url, bodies) = spawn_gemini_server(responses).await;
        let error = collect_gemini_events(&base_url).await.unwrap_err();
        assert!(
            error.to_string().contains("connection lost mid-stream")
                || error.to_string().contains("stream disconnected"),
            "{error}"
        );
        assert_eq!(bodies.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn gemini_continuation_errors_without_token_and_stops_on_length() {
        let responses = vec![MockResponse::Sse(vec![
            text_response("Partial", json!({})),
            continuation_response(None),
        ])];
        let (base_url, bodies) = spawn_gemini_server(responses).await;
        let error = collect_gemini_events(&base_url).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Gemini continued the response without a token"),
            "{error}"
        );
        assert_eq!(bodies.lock().unwrap().len(), 1);

        let responses = vec![MockResponse::Sse(vec![text_response(
            "Partial",
            json!({"finishReason": "MAX_TOKENS", "continuationToken": "token-1"}),
        )])];
        let (base_url, bodies) = spawn_gemini_server(responses).await;
        let events = collect_gemini_events(&base_url).await.unwrap();
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::Done { finish_reason: Some(reason) } if reason == "MAX_TOKENS"
        )));
        assert_eq!(bodies.lock().unwrap().len(), 1);
    }

    fn tool_with_images(id: &str, name: &str, text: &str, images: Vec<ImagePart>) -> ChatMessage {
        ChatMessage {
            role: "tool".to_string(),
            content: Some(text.to_string()),
            tool_calls: None,
            tool_call_id: Some(id.to_string()),
            name: Some(name.to_string()),
            images,
            reasoning: Vec::new(),
            text_native: None,
            compaction: None,
        }
    }

    fn data_url(mime: &str, data: &str) -> String {
        format!("data:{mime};base64,{data}")
    }

    #[test]
    fn lowers_tool_media_legacy_and_nests_for_gemini3() {
        let config = test_config("google", "gemini-2.5-flash");
        let messages = vec![
            ChatMessage::assistant_tool_calls(
                None,
                vec![ToolCall::function(
                    "call_image",
                    "read",
                    r#"{"path":"pixel.png"}"#,
                )],
            ),
            tool_with_images(
                "call_image",
                "read",
                "Image read successfully",
                vec![
                    ImagePart {
                        url: data_url("image/png", "AAECAw=="),
                        note: "pixel.png".to_string(),
                        mime_type: None,
                        native: None,
                    },
                    ImagePart {
                        url: data_url("application/pdf", "JVBERi0xLjQ="),
                        note: String::new(),
                        mime_type: None,
                        native: None,
                    },
                ],
            ),
        ];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
            native: None,
        })
        .unwrap();
        assert_eq!(
            body["contents"],
            json!([
                {
                    "role": "model",
                    "parts": [{
                        "functionCall": {"name": "read", "args": {"path": "pixel.png"}},
                        "thoughtSignature": "skip_thought_signature_validator",
                    }],
                },
                {
                    "role": "user",
                    "parts": [{
                        "functionResponse": {
                            "name": "read",
                            "response": {"name": "read", "content": "Image read successfully"},
                        },
                    }],
                },
                {
                    "role": "user",
                    "parts": [
                        {"text": "Attached media from tool result:"},
                        {"inlineData": {"mimeType": "image/png", "data": "AAECAw=="}},
                        {"inlineData": {"mimeType": "application/pdf", "data": "JVBERi0xLjQ="}},
                    ],
                },
            ])
        );

        let config = test_config("google", "gemini-3-flash-preview");
        let messages = vec![
            ChatMessage::assistant_tool_calls(
                None,
                vec![ToolCall::function(
                    "call_image",
                    "read",
                    r#"{"path":"pixel.png"}"#,
                )],
            ),
            tool_with_images(
                "call_image",
                "read",
                "Image read successfully",
                vec![ImagePart {
                    url: data_url("image/png", "AAECAw=="),
                    note: "pixel.png".to_string(),
                    mime_type: None,
                    native: None,
                }],
            ),
        ];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
            native: None,
        })
        .unwrap();
        assert_eq!(
            body["contents"],
            json!([
                {
                    "role": "model",
                    "parts": [{
                        "functionCall": {
                            "id": "call_image",
                            "name": "read",
                            "args": {"path": "pixel.png"},
                        },
                        "thoughtSignature": "skip_thought_signature_validator",
                    }],
                },
                {
                    "role": "user",
                    "parts": [{
                        "functionResponse": {
                            "id": "call_image",
                            "name": "read",
                            "response": {"name": "read", "content": "Image read successfully"},
                            "parts": [{"inlineData": {"mimeType": "image/png", "data": "AAECAw=="}}],
                        },
                    }],
                },
            ])
        );

        assert!(routes_legacy_tool_media("gemini-2.5-flash"));
        assert!(routes_legacy_tool_media("gemini-2-5-flash"));
        assert!(routes_legacy_tool_media("gemini-2.5"));
        assert!(!routes_legacy_tool_media("gemini-2.5x"));
        assert!(!routes_legacy_tool_media("gemini-3-flash-preview"));
        assert!(!routes_legacy_tool_media("gemma-3-27b-it"));
    }

    #[test]
    fn lowers_tool_media_with_empty_text_and_strips_data_urls() {
        let config = test_config("google", "gemini-2.5-flash");
        let messages = vec![
            ChatMessage::user_with_images(
                "",
                vec![ImagePart {
                    url: data_url("image/png", "AAEC"),
                    note: String::new(),
                    mime_type: None,
                    native: None,
                }],
            ),
            tool_with_images(
                "call_image",
                "read",
                "",
                vec![ImagePart {
                    url: data_url("image/jpeg", "/9j/"),
                    note: String::new(),
                    mime_type: None,
                    native: None,
                }],
            ),
        ];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
            native: None,
        })
        .unwrap();
        assert_eq!(
            body["contents"],
            json!([
                {
                    "role": "user",
                    "parts": [{"inlineData": {"mimeType": "image/png", "data": "AAEC"}}],
                },
                {
                    "role": "user",
                    "parts": [{
                        "functionResponse": {
                            "name": "read",
                            "response": {"name": "read", "content": ""},
                        },
                    }],
                },
                {
                    "role": "user",
                    "parts": [
                        {"text": "Attached media from tool result:"},
                        {"inlineData": {"mimeType": "image/jpeg", "data": "/9j/"}},
                    ],
                },
            ])
        );
    }

    #[test]
    fn flushes_pending_tool_media_before_system_updates_and_merges_legacy_turns() {
        let config = test_config("google", "gemini-2.5-flash");
        let messages = vec![
            ChatMessage::assistant_tool_calls(
                None,
                vec![ToolCall::function("call_1", "shot", "{}")],
            ),
            tool_with_images(
                "call_1",
                "shot",
                "",
                vec![ImagePart {
                    url: data_url("image/png", "AAEC"),
                    note: String::new(),
                    mime_type: None,
                    native: None,
                }],
            ),
            ChatMessage::system("Update."),
        ];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
            native: None,
        })
        .unwrap();
        assert_eq!(
            body["contents"],
            json!([
                {
                    "role": "model",
                    "parts": [{
                        "functionCall": {"name": "shot", "args": {}},
                        "thoughtSignature": "skip_thought_signature_validator",
                    }],
                },
                {
                    "role": "user",
                    "parts": [{
                        "functionResponse": {
                            "name": "shot",
                            "response": {"name": "shot", "content": ""},
                        },
                    }],
                },
                {
                    "role": "user",
                    "parts": [
                        {"text": "Attached media from tool result:"},
                        {"inlineData": {"mimeType": "image/png", "data": "AAEC"}},
                        {"text": "<system-update>\nUpdate.\n</system-update>"},
                    ],
                },
            ])
        );

        let messages = vec![
            ChatMessage::assistant_tool_calls(
                None,
                vec![
                    ToolCall::function("call_1", "shot", "{}"),
                    ToolCall::function("call_2", "shot", "{}"),
                ],
            ),
            tool_with_images(
                "call_1",
                "shot",
                "",
                vec![ImagePart {
                    url: data_url("image/png", "AAEC"),
                    note: String::new(),
                    mime_type: None,
                    native: None,
                }],
            ),
            tool_with_images("call_2", "shot", "no image here", Vec::new()),
        ];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
            native: None,
        })
        .unwrap();
        assert_eq!(
            body["contents"],
            json!([
                {
                    "role": "model",
                    "parts": [
                        {
                            "functionCall": {"name": "shot", "args": {}},
                            "thoughtSignature": "skip_thought_signature_validator",
                        },
                        {
                            "functionCall": {"name": "shot", "args": {}},
                            "thoughtSignature": "skip_thought_signature_validator",
                        },
                    ],
                },
                {
                    "role": "user",
                    "parts": [
                        {
                            "functionResponse": {
                                "name": "shot",
                                "response": {"name": "shot", "content": ""},
                            },
                        },
                        {
                            "functionResponse": {
                                "name": "shot",
                                "response": {"name": "shot", "content": "no image here"},
                            },
                        },
                    ],
                },
                {
                    "role": "user",
                    "parts": [
                        {"text": "Attached media from tool result:"},
                        {"inlineData": {"mimeType": "image/png", "data": "AAEC"}},
                    ],
                },
            ])
        );
    }

    #[test]
    fn lowers_generation_options_and_tool_choice_from_native() {
        let config = test_config("google", "gemini-3-pro");
        let tools = vec![json!({
            "type": "function",
            "function": {
                "name": "lookup",
                "description": "Lookup data",
                "parameters": {"type": "object", "properties": {}},
            },
        })];
        let native = json!({
            "topP": 0.8,
            "topK": 12,
            "frequencyPenalty": 0.3,
            "presencePenalty": 0.4,
            "seed": 42,
            "stop": ["done"],
            "maxTokens": 40,
            "toolChoice": {"type": "tool", "name": "lookup"},
        });
        let body = build_body(&RequestBody {
            config: &config,
            messages: &[ChatMessage::user("Say hello.")],
            tools: &tools,
            temperature: 0.2,
            effort: None,
            max_output_tokens: None,
            native: Some(&native),
        })
        .unwrap();
        assert_eq!(
            body["generationConfig"],
            json!({
                "maxOutputTokens": 40,
                "temperature": 0.2,
                "topP": 0.8,
                "topK": 12,
                "frequencyPenalty": 0.3,
                "presencePenalty": 0.4,
                "seed": 42,
                "stopSequences": ["done"],
            })
        );
        assert_eq!(
            body["toolConfig"],
            json!({
                "functionCallingConfig": {
                    "mode": "ANY",
                    "allowedFunctionNames": ["lookup"],
                }
            })
        );

        for (choice, expected) in [
            (json!("auto"), json!({"mode": "AUTO"})),
            (json!("none"), json!({"mode": "NONE"})),
            (json!("required"), json!({"mode": "ANY"})),
            (json!({"type": "auto"}), json!({"mode": "AUTO"})),
            (json!({"type": "none"}), json!({"mode": "NONE"})),
            (json!({"type": "required"}), json!({"mode": "ANY"})),
        ] {
            let body = build_body(&RequestBody {
                config: &config,
                messages: &[ChatMessage::user("hi")],
                tools: &tools,
                temperature: 0.0,
                effort: None,
                max_output_tokens: None,
                native: Some(&json!({"toolChoice": choice})),
            })
            .unwrap();
            assert_eq!(
                body["toolConfig"],
                json!({"functionCallingConfig": expected}),
                "{choice}"
            );
        }
        let no_tools = build_body(&RequestBody {
            config: &config,
            messages: &[ChatMessage::user("hi")],
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
            native: Some(&json!({"toolChoice": "required"})),
        })
        .unwrap();
        assert!(no_tools.get("toolConfig").is_none());
        assert!(
            build_body(&RequestBody {
                config: &config,
                messages: &[ChatMessage::user("hi")],
                tools: &tools,
                temperature: 0.0,
                effort: None,
                max_output_tokens: None,
                native: Some(&json!({"toolChoice": {"type": "sometimes"}})),
            })
            .is_err()
        );
    }

    #[test]
    fn stream_parser_emits_inline_media_events_and_replays_them() {
        let chunk = json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [
                        {
                            "inlineData": {"mimeType": "image/png", "data": "AAECAw=="},
                            "thoughtSignature": "sig_1",
                        },
                        {
                            "inlineData": {"mimeType": "image/jpeg", "data": "BAUG"},
                        },
                        {"text": "Done"},
                    ],
                },
                "finishReason": "STOP",
            }],
        });
        let mut parser = GeminiStreamParser::default();
        let mut events = parser.parse_event(&chunk.to_string()).unwrap();
        events.extend(parser.finish());
        assert!(matches!(
            &events[0],
            ProviderEvent::Media(media)
                if media.mime_type == "image/png"
                    && media.data == "AAECAw=="
                    && media.native == Some(json!({"thoughtSignature": "sig_1"}))
        ));
        assert!(matches!(
            &events[1],
            ProviderEvent::Media(media)
                if media.mime_type == "image/jpeg" && media.data == "BAUG" && media.native.is_none()
        ));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ProviderEvent::Text(text) if text == "Done"))
        );
        assert!(
            parser
                .parse_event(
                    &json!({
                        "candidates": [{"content": {"role": "model", "parts": [{"inlineData": {"mimeType": "image/png"}}]}}],
                    })
                    .to_string(),
                )
                .is_err()
        );

        let config = test_config("google", "gemini-3-pro");
        let messages = vec![
            ChatMessage::user("Draw a cat"),
            ChatMessage {
                role: "assistant".to_string(),
                content: Some("Here you go.".to_string()),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                images: vec![ImagePart {
                    url: "data:image/png;base64,AAECAw==".to_string(),
                    note: String::new(),
                    mime_type: None,
                    native: Some(crate::NativeContent::new(
                        json!({"thoughtSignature": "sig_1"}),
                        "google",
                        "gemini-3-pro",
                        "google",
                    )),
                }],
                reasoning: Vec::new(),
                text_native: None,
                compaction: None,
            },
            ChatMessage::user("Now make it orange"),
        ];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
            native: None,
        })
        .unwrap();
        assert_eq!(
            body["contents"][1],
            json!({
                "role": "model",
                "parts": [
                    {"text": "Here you go."},
                    {
                        "inlineData": {"mimeType": "image/png", "data": "AAECAw=="},
                        "thoughtSignature": "sig_1",
                    },
                ],
            })
        );
    }

    #[test]
    fn lowers_remote_video_file_data_and_mime_overrides() {
        let config = test_config("google", "gemini-3-flash-preview");
        let messages = vec![ChatMessage::user_with_images(
            "",
            vec![
                ImagePart {
                    url: "https://example.test/clip.mp4".to_string(),
                    note: String::new(),
                    mime_type: Some("video/mp4".to_string()),
                    native: None,
                },
                ImagePart {
                    url: "gs://example-bucket/clip.mov".to_string(),
                    note: String::new(),
                    mime_type: Some("video/quicktime".to_string()),
                    native: None,
                },
                ImagePart {
                    url: "data:image/png;base64,AAAA".to_string(),
                    note: String::new(),
                    mime_type: Some("audio/wav".to_string()),
                    native: None,
                },
            ],
        )];
        let build = |messages: &[ChatMessage]| {
            build_body(&RequestBody {
                config: &config,
                messages,
                tools: &[],
                temperature: 0.0,
                effort: None,
                max_output_tokens: None,
                native: None,
            })
        };
        let body = build(&messages).unwrap();
        assert_eq!(
            body["contents"],
            json!([{
                "role": "user",
                "parts": [
                    {"fileData": {"mimeType": "video/mp4", "fileUri": "https://example.test/clip.mp4"}},
                    {"fileData": {"mimeType": "video/quicktime", "fileUri": "gs://example-bucket/clip.mov"}},
                    {"inlineData": {"mimeType": "audio/wav", "data": "AAAA"}},
                ],
            }])
        );

        let remote_image = vec![ChatMessage::user_with_images(
            "",
            vec![ImagePart {
                url: "https://example.test/image.png".to_string(),
                note: String::new(),
                mime_type: Some("image/png".to_string()),
                native: None,
            }],
        )];
        let error = build(&remote_image).unwrap_err();
        assert!(
            error.to_string().contains("requires inline media"),
            "{error}"
        );
    }
}
