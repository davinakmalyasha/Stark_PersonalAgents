//! Anthropic Messages protocol: request lowering and SSE stream parser.
//!
//! Ports upstream `vendor/opencode/packages/ai/src/protocols/anthropic-messages.ts`
//! for the Stark message/tool surface, including adaptive and explicit budgeted
//! thinking, native provider-option decoding/passthrough, thinking block
//! binding defaults, signed / redacted reasoning replay, and automatic
//! prompt-cache breakpoints (`cache_control` on the last tool, system
//! boundaries and conversation tail, with request TTL and the four-breakpoint
//! cap), hosted server tool call/result round-trips, in-band compaction
//! blocks and mid-conversation tool updates. Provider-native compaction
//! lifecycle persistence is owned by the caller (upstream contract).

use std::collections::BTreeMap;
use std::sync::LazyLock;

use base64::Engine as _;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::cache::{Breakpoints, CacheSetting, MessageMark, valid_ttl as valid_cache_ttl};
use crate::{
    ChatMessage, HostedToolResult, ImagePart, ProviderConfig, ProviderError, ProviderEvent,
    ProviderProtocol, ProviderSession, Usage, js_json, usage_cache_ttl, wrap_system_update,
};

pub(crate) const DEFAULT_MAX_TOKENS: u64 = 32_000;
pub(crate) const VERSION: &str = "2023-06-01";
const INTERLEAVED_THINKING_BETA: &str = "interleaved-thinking-2025-05-14";
const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";

const SSE_EVENT_NAMES: &[&str] = &[
    "message",
    "message_start",
    "message_delta",
    "message_stop",
    "content_block_start",
    "content_block_delta",
    "content_block_stop",
    "ping",
    "error",
];

const STREAM_BLOCK_TYPES: &[&str] = &[
    "compaction",
    "text",
    "thinking",
    "redacted_thinking",
    "tool_use",
    "server_tool_use",
];

const STREAM_DELTA_TYPES: &[&str] = &[
    "compaction_delta",
    "text_delta",
    "thinking_delta",
    "signature_delta",
    "input_json_delta",
];

const SERVER_TOOL_RESULT_TYPES: &[&str] = &[
    "web_search_tool_result",
    "code_execution_tool_result",
    "web_fetch_tool_result",
];

pub(crate) struct RequestBody<'a> {
    pub config: &'a ProviderConfig,
    pub messages: &'a [ChatMessage],
    /// Projected model-facing tool specs (OpenAI Chat function shape).
    pub tools: &'a [Value],
    pub temperature: f64,
    pub effort: Option<&'a str>,
    pub max_tokens: u64,
    /// Resolved upstream model `native` provider options.
    pub native: Option<&'a Value>,
    /// Request-level cache policy (upstream `request.cache`).
    pub cache: CacheSetting,
}

pub(crate) fn endpoint(config: &ProviderConfig, native: bool) -> String {
    let base = config.base_url.trim_end_matches('/');
    let with_beta = native && config.mode.eq_ignore_ascii_case("anthropic");
    if base.ends_with("/messages?beta=true") {
        return base.to_string();
    }
    if base.ends_with("/messages") {
        return if with_beta {
            format!("{base}?beta=true")
        } else {
            base.to_string()
        };
    }
    if with_beta {
        format!("{base}/messages?beta=true")
    } else {
        format!("{base}/messages")
    }
}

pub(crate) fn headers(
    config: &ProviderConfig,
    body: &Value,
    native: bool,
    session: Option<ProviderSession<'_>>,
) -> Vec<(&'static str, String)> {
    let mut headers = vec![
        ("x-api-key", config.api_key.clone()),
        ("anthropic-version", VERSION.to_string()),
    ];
    if native {
        headers.push(("anthropic-beta", required_beta_headers(body).join(",")));
    }
    headers.extend(crate::session_headers(config, session));
    headers
}

fn required_beta_headers(body: &Value) -> Vec<&'static str> {
    let mut betas = vec![INTERLEAVED_THINKING_BETA];
    let messages = body.get("messages").and_then(Value::as_array);
    let requests_compaction = body
        .pointer("/context_management/edits")
        .and_then(Value::as_array)
        .is_some_and(|edits| !edits.is_empty())
        || messages.is_some_and(|messages| {
            messages.iter().any(|message| {
                message
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|blocks| {
                        blocks.iter().any(|block| {
                            block.get("type").and_then(Value::as_str) == Some("compaction")
                        })
                    })
            })
        });
    if requests_compaction {
        betas.push("compact-2026-01-12");
    }
    if messages.is_some_and(|messages| {
        messages.iter().any(|message| {
            message.get("role").and_then(Value::as_str) == Some("system")
                && message.get("output_config").is_some()
        })
    }) {
        betas.push("mid-conversation-output-config-2026-07-01");
    }
    if messages.is_some_and(|messages| {
        messages.iter().any(|message| {
            message.get("role").and_then(Value::as_str) == Some("system")
                && message
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|blocks| {
                        blocks.iter().any(|block| {
                            matches!(
                                block.get("type").and_then(Value::as_str),
                                Some("tool_addition" | "tool_removal")
                            )
                        })
                    })
        })
    }) {
        betas.push("inline-tools-2026-09-15");
    }
    if body.get("speed").is_some() {
        betas.push("fast-mode-2026-02-01");
    }
    if let Some(thinking) = body.get("thinking")
        && !is_thinking_off(thinking)
        && thinking.get("block_binding").is_some()
    {
        betas.push(THINKING_BINDING_BETA);
    }
    betas
}

fn is_thinking_off(thinking: &Value) -> bool {
    matches!(
        thinking.get("type").and_then(Value::as_str),
        Some("disabled" | "between_tools")
    )
}

#[derive(Clone, Debug)]
struct ClaudeVersion {
    family: String,
    major: u32,
    minor: u32,
}

static CLAUDE_VERSION_FAMILY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|[./])(?:claude-)?(?P<family>opus|sonnet|haiku|fable|mythos)-(?P<major>\d+)(?:[.-](?P<minor>\d{1,2}))?(?:$|[-:@])",
    )
    .expect("valid claude family version regex")
});
static CLAUDE_VERSION_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|[./])claude-(?P<major>\d+)(?:[.-](?P<minor>\d{1,2}))?-(?P<family>opus|sonnet|haiku|fable|mythos)(?:$|[-:@])",
    )
    .expect("valid claude numbered version regex")
});

fn claude_version(id: &str) -> Option<ClaudeVersion> {
    let lowered = id.to_lowercase();
    let captures = CLAUDE_VERSION_FAMILY
        .captures(&lowered)
        .or_else(|| CLAUDE_VERSION_NUMBER.captures(&lowered))?;
    Some(ClaudeVersion {
        family: captures.name("family")?.as_str().to_string(),
        major: captures.name("major")?.as_str().parse().ok()?,
        minor: captures
            .name("minor")
            .and_then(|value| value.as_str().parse().ok())
            .unwrap_or(0),
    })
}

fn supports_native_system_updates(model_id: &str) -> bool {
    let Some(version) = claude_version(model_id) else {
        return false;
    };
    if version.family == "opus" && version.major == 4 {
        return version.minor >= 8;
    }
    version.major >= 5
}

fn supports_effort_updates(model_id: &str) -> bool {
    let Some(version) = claude_version(model_id) else {
        return false;
    };
    if version.family == "opus" && version.major >= 5 {
        return true;
    }
    version.major > 5 || (version.major == 5 && version.minor >= 1)
}

/// Upstream `claudeInfo(...).manual`: Claude 3.7 and Claude 4 before 4.6 use
/// budgeted thinking rather than adaptive thinking.
fn manual_thinking(version: &ClaudeVersion) -> bool {
    (version.major == 3 && version.minor == 7) || (version.major == 4 && version.minor < 6)
}

fn supports_adaptive_thinking(model_id: &str) -> bool {
    claude_version(model_id).is_some_and(|version| !manual_thinking(&version))
}

fn manual_thinking_model(model_id: &str) -> bool {
    claude_version(model_id).is_some_and(|version| manual_thinking(&version))
}

fn is_opus_4_5(model_id: &str) -> bool {
    claude_version(model_id)
        .is_some_and(|version| version.family == "opus" && version.major == 4 && version.minor == 5)
}

/// Upstream `supportsThinkingBlockBinding`: Claude 5.1 and later add the
/// `block_binding` control (and beta header) by default.
fn supports_thinking_block_binding(model_id: &str) -> bool {
    claude_version(model_id)
        .is_some_and(|version| version.major > 5 || (version.major == 5 && version.minor >= 1))
}

/// Upstream `requireThinkingSignature` when the model carries no explicit
/// compatibility override: routes known to accept unsigned thinking blocks
/// (or an empty signature the route itself streamed) replay them with `""`.
fn allow_empty_thinking_signature(config: &ProviderConfig, signature: Option<&str>) -> bool {
    if signature == Some("") {
        return true;
    }
    let provider = config.mode.to_lowercase();
    let model = config.model.to_lowercase();
    let base_url = config.base_url.to_lowercase();
    if matches!(
        provider.as_str(),
        "kimi-for-coding" | "moonshotai" | "moonshotai-cn"
    ) || model.starts_with("kimi-")
        || base_url.contains("api.kimi.com/coding")
        || base_url.contains("api.moonshot.ai/anthropic")
        || base_url.contains("api.moonshot.cn/anthropic")
    {
        return true;
    }
    if provider.contains("xiaomi") || model.contains("mimo") || base_url.contains("xiaomimimo.com")
    {
        return true;
    }
    if model.starts_with("qwen") || model.starts_with("minimax-") {
        return true;
    }
    false
}

fn lower_reasoning_block(part: &crate::ReasoningPart, config: &ProviderConfig) -> Option<Value> {
    let metadata_key = crate::metadata_key(ProviderProtocol::AnthropicMessages, config);
    let native = part
        .can_replay(config, &metadata_key)
        .then_some(part.native.as_ref())
        .flatten();
    let signature = native
        .and_then(|native| native.get("signature"))
        .and_then(Value::as_str);
    let redacted = native
        .and_then(|native| native.get("redactedData"))
        .and_then(Value::as_str);
    if signature.is_none()
        && let Some(data) = redacted
    {
        return Some(json!({"type": "redacted_thinking", "data": data}));
    }
    match signature {
        Some(signature) if !signature.trim().is_empty() => Some(json!({
            "type": "thinking",
            "thinking": part.text,
            "signature": signature,
        })),
        signature if part.text.trim().is_empty() => {
            let _ = signature;
            None
        }
        signature => {
            let empty = signature == Some("");
            // Upstream checks the original string (`signature === ""`) before
            // route inference; an empty streamed signature always round-trips.
            if empty || allow_empty_thinking_signature(config, None) {
                Some(json!({
                    "type": "thinking",
                    "thinking": part.text,
                    "signature": "",
                }))
            } else {
                None
            }
        }
    }
}

#[derive(Clone, Debug)]
enum AnthropicThinking {
    Enabled {
        budget_tokens: Value,
        display: Option<String>,
        block_binding: Option<Value>,
    },
    Adaptive {
        display: Option<String>,
        block_binding: Option<Value>,
    },
    Disabled,
    BetweenTools,
}

impl AnthropicThinking {
    fn is_off(&self) -> bool {
        matches!(self, Self::Disabled | Self::BetweenTools)
    }

    fn to_value(&self) -> Value {
        match self {
            Self::Enabled {
                budget_tokens,
                display,
                block_binding,
            } => {
                let mut object = Map::new();
                object.insert("type".to_string(), json!("enabled"));
                object.insert("budget_tokens".to_string(), budget_tokens.clone());
                if let Some(display) = display {
                    object.insert("display".to_string(), json!(display));
                }
                if let Some(binding) = block_binding {
                    object.insert("block_binding".to_string(), binding.clone());
                }
                Value::Object(object)
            }
            Self::Adaptive {
                display,
                block_binding,
            } => {
                let mut object = Map::new();
                object.insert("type".to_string(), json!("adaptive"));
                if let Some(display) = display {
                    object.insert("display".to_string(), json!(display));
                }
                if let Some(binding) = block_binding {
                    object.insert("block_binding".to_string(), binding.clone());
                }
                Value::Object(object)
            }
            Self::Disabled => json!({"type": "disabled"}),
            Self::BetweenTools => json!({"type": "between_tools"}),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct AnthropicNativeOptions {
    thinking: Option<AnthropicThinking>,
    effort: Option<String>,
    output_config: Option<(Option<String>, Option<Value>)>,
    context_management: Option<Value>,
    service_tier: Option<String>,
    speed: Option<String>,
    metadata: Option<Value>,
    container: Option<Value>,
    inference_geo: Option<String>,
    cache_control: Option<Value>,
    top_p: Option<f64>,
    top_k: Option<Value>,
    stop: Option<Vec<String>>,
    tool_choice: Option<crate::ToolChoice>,
    passthrough: Map<String, Value>,
}

fn lower_tool_choice(choice: &crate::ToolChoice) -> Value {
    let mut output = Map::new();
    match choice {
        crate::ToolChoice::Auto {
            disable_parallel_tool_use,
        } => {
            output.insert("type".to_string(), json!("auto"));
            if let Some(disable) = disable_parallel_tool_use {
                output.insert("disable_parallel_tool_use".to_string(), json!(disable));
            }
        }
        crate::ToolChoice::None { .. } => {
            output.insert("type".to_string(), json!("none"));
        }
        crate::ToolChoice::Required {
            disable_parallel_tool_use,
        } => {
            output.insert("type".to_string(), json!("any"));
            if let Some(disable) = disable_parallel_tool_use {
                output.insert("disable_parallel_tool_use".to_string(), json!(disable));
            }
        }
        crate::ToolChoice::Tool {
            name,
            disable_parallel_tool_use,
        } => {
            output.insert("type".to_string(), json!("tool"));
            output.insert("name".to_string(), json!(name));
            if let Some(disable) = disable_parallel_tool_use {
                output.insert("disable_parallel_tool_use".to_string(), json!(disable));
            }
        }
    }
    Value::Object(output)
}

fn parse_thinking_block_binding(value: &Value) -> Result<Value, ProviderError> {
    let object = value.as_object().ok_or_else(|| {
        invalid_request("Anthropic Messages thinking.block_binding must be an object")
    })?;
    let mut output = Map::new();
    if let Some(behavior) = object.get("prefix_mismatch_behavior") {
        if !behavior.is_string() {
            return Err(invalid_request(
                "Anthropic Messages thinking.block_binding.prefix_mismatch_behavior must be a string",
            ));
        }
        output.insert("prefix_mismatch_behavior".to_string(), behavior.clone());
    }
    Ok(Value::Object(output))
}

fn parse_thinking_fields(
    object: &Map<String, Value>,
) -> Result<(Option<String>, Option<Value>), ProviderError> {
    let display = match object.get("display") {
        None => None,
        Some(Value::String(display)) => Some(display.clone()),
        Some(_) => {
            return Err(invalid_request(
                "Anthropic Messages thinking.display must be a string",
            ));
        }
    };
    let block_binding = match object.get("block_binding") {
        None => None,
        Some(value) => Some(parse_thinking_block_binding(value)?),
    };
    Ok((display, block_binding))
}

fn parse_thinking(value: &Value) -> Result<AnthropicThinking, ProviderError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_request("Anthropic Messages thinking must be an object"))?;
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_request("Anthropic Messages thinking.type must be a string"))?;
    match kind {
        "enabled" => {
            let budget_tokens = match (object.get("budgetTokens"), object.get("budget_tokens")) {
                (Some(Value::Number(number)), _) => Value::Number(number.clone()),
                (None, Some(Value::Number(number))) => Value::Number(number.clone()),
                _ => {
                    return Err(invalid_request(
                        "Anthropic Messages thinking of type enabled requires a numeric budgetTokens or budget_tokens",
                    ));
                }
            };
            let (display, block_binding) = parse_thinking_fields(object)?;
            Ok(AnthropicThinking::Enabled {
                budget_tokens,
                display,
                block_binding,
            })
        }
        "adaptive" => {
            let (display, block_binding) = parse_thinking_fields(object)?;
            Ok(AnthropicThinking::Adaptive {
                display,
                block_binding,
            })
        }
        "disabled" => Ok(AnthropicThinking::Disabled),
        "between_tools" => Ok(AnthropicThinking::BetweenTools),
        other => Err(invalid_request(format!(
            "Anthropic Messages thinking.type must be enabled, adaptive, disabled or between_tools, got '{other}'"
        ))),
    }
}

fn parse_output_config(value: &Value) -> Result<(Option<String>, Option<Value>), ProviderError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_request("Anthropic Messages output_config must be an object"))?;
    let effort = match object.get("effort") {
        None | Some(Value::Null) => None,
        Some(Value::String(effort)) => Some(effort.clone()),
        Some(_) => {
            return Err(invalid_request(
                "Anthropic Messages output_config.effort must be a string or null",
            ));
        }
    };
    let format = match object.get("format") {
        None | Some(Value::Null) => None,
        Some(Value::Object(format)) => {
            if format.get("type").and_then(Value::as_str) != Some("json_schema") {
                return Err(invalid_request(
                    "Anthropic Messages output_config.format.type must be json_schema",
                ));
            }
            let schema = format
                .get("schema")
                .and_then(Value::as_object)
                .ok_or_else(|| {
                    invalid_request(
                        "Anthropic Messages output_config.format.schema must be an object",
                    )
                })?;
            let mut output = Map::new();
            output.insert("type".to_string(), json!("json_schema"));
            output.insert("schema".to_string(), Value::Object(schema.clone()));
            Some(Value::Object(output))
        }
        Some(_) => {
            return Err(invalid_request(
                "Anthropic Messages output_config.format must be an object or null",
            ));
        }
    };
    Ok((effort, format))
}

fn parse_cache_control(value: &Value) -> Result<Value, ProviderError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_request("Anthropic Messages cache_control must be an object"))?;
    if object.get("type").and_then(Value::as_str) != Some("ephemeral") {
        return Err(invalid_request(
            "Anthropic Messages cache_control.type must be ephemeral",
        ));
    }
    let mut output = Map::new();
    output.insert("type".to_string(), json!("ephemeral"));
    if let Some(ttl) = object.get("ttl") {
        let Some(ttl) = ttl.as_str().filter(|ttl| valid_cache_ttl(ttl)) else {
            return Err(invalid_request(
                "Anthropic Messages cache_control.ttl must be a duration such as 5m or 1h",
            ));
        };
        output.insert("ttl".to_string(), json!(ttl));
    }
    Ok(Value::Object(output))
}

fn parse_metadata(value: &Value) -> Result<Value, ProviderError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_request("Anthropic Messages metadata must be an object"))?;
    let mut output = Map::new();
    if let Some(user_id) = object.get("user_id") {
        if !user_id.is_null() && !user_id.is_string() {
            return Err(invalid_request(
                "Anthropic Messages metadata.user_id must be a string or null",
            ));
        }
        output.insert("user_id".to_string(), user_id.clone());
    }
    Ok(Value::Object(output))
}

fn parse_container(value: &Value) -> Result<Value, ProviderError> {
    match value {
        Value::String(_) => Ok(value.clone()),
        Value::Object(object) => {
            let mut output = Map::new();
            if let Some(id) = object.get("id") {
                if !id.is_null() && !id.is_string() {
                    return Err(invalid_request(
                        "Anthropic Messages container.id must be a string or null",
                    ));
                }
                output.insert("id".to_string(), id.clone());
            }
            if let Some(skills) = object.get("skills") {
                if !skills.is_null()
                    && !skills
                        .as_array()
                        .is_some_and(|items| items.iter().all(Value::is_object))
                {
                    return Err(invalid_request(
                        "Anthropic Messages container.skills must be an array of objects or null",
                    ));
                }
                output.insert("skills".to_string(), skills.clone());
            }
            Ok(Value::Object(output))
        }
        _ => Err(invalid_request(
            "Anthropic Messages container must be a string or an object",
        )),
    }
}

fn parse_context_management(value: &Value) -> Result<Value, ProviderError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_request("Anthropic Messages contextManagement must be an object"))?;
    let edits = object
        .get("edits")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            invalid_request("Anthropic Messages contextManagement.edits must be an array")
        })?;
    let mut output_edits = Vec::with_capacity(edits.len());
    for edit in edits {
        let edit = edit.as_object().ok_or_else(|| {
            invalid_request("Anthropic Messages contextManagement edit must be an object")
        })?;
        if edit.get("type").and_then(Value::as_str) != Some("compact_20260112") {
            return Err(invalid_request(
                "Anthropic Messages contextManagement edit type must be compact_20260112",
            ));
        }
        let mut output = Map::new();
        output.insert("type".to_string(), json!("compact_20260112"));
        if let Some(trigger) = edit.get("trigger") {
            let trigger = trigger.as_object().ok_or_else(|| {
                invalid_request("Anthropic Messages contextManagement trigger must be an object")
            })?;
            let kind = trigger.get("type").and_then(Value::as_str);
            let amount = trigger
                .get("value")
                .and_then(Value::as_u64)
                .filter(|amount| *amount >= 50_000);
            if kind != Some("input_tokens") || amount.is_none() {
                return Err(invalid_request(
                    "Anthropic Messages contextManagement trigger must be input_tokens with an integer value of at least 50000",
                ));
            }
            let mut output_trigger = Map::new();
            output_trigger.insert("type".to_string(), json!("input_tokens"));
            output_trigger.insert("value".to_string(), json!(amount.unwrap_or(0)));
            output.insert("trigger".to_string(), Value::Object(output_trigger));
        }
        if let Some(pause) = edit.get("pauseAfterCompaction") {
            if !pause.is_boolean() {
                return Err(invalid_request(
                    "Anthropic Messages contextManagement pauseAfterCompaction must be a boolean",
                ));
            }
            output.insert("pause_after_compaction".to_string(), pause.clone());
        }
        if let Some(instructions) = edit.get("instructions") {
            if !instructions.is_string() {
                return Err(invalid_request(
                    "Anthropic Messages contextManagement instructions must be a string",
                ));
            }
            output.insert("instructions".to_string(), instructions.clone());
        }
        output_edits.push(Value::Object(output));
    }
    Ok(json!({"edits": output_edits}))
}

fn parse_native_options(native: Option<&Value>) -> Result<AnthropicNativeOptions, ProviderError> {
    let mut parsed = AnthropicNativeOptions::default();
    let Some(native) = native else {
        return Ok(parsed);
    };
    let object = native
        .as_object()
        .ok_or_else(|| invalid_request("Anthropic Messages provider options must be an object"))?;
    const KNOWN: [&str; 18] = [
        "contextManagement",
        "thinking",
        "effort",
        "service_tier",
        "serviceTier",
        "speed",
        "metadata",
        "container",
        "inference_geo",
        "inferenceGeo",
        "cache_control",
        "cacheControl",
        "output_config",
        "outputConfig",
        "topP",
        "topK",
        "stop",
        "toolChoice",
    ];
    for (key, value) in object {
        if !KNOWN.contains(&key.as_str()) {
            parsed.passthrough.insert(key.clone(), value.clone());
        }
    }
    if let Some(thinking) = object.get("thinking") {
        parsed.thinking = Some(parse_thinking(thinking)?);
    }
    if let Some(effort) = object.get("effort") {
        let Some(effort) = effort.as_str() else {
            return Err(invalid_request(
                "Anthropic Messages effort must be a string",
            ));
        };
        parsed.effort = Some(effort.to_string());
    }
    if let Some(output_config) = object
        .get("output_config")
        .or_else(|| object.get("outputConfig"))
    {
        parsed.output_config = Some(parse_output_config(output_config)?);
    }
    if let Some(context_management) = object.get("contextManagement") {
        parsed.context_management = Some(parse_context_management(context_management)?);
    }
    if let Some(service_tier) = object
        .get("service_tier")
        .or_else(|| object.get("serviceTier"))
    {
        let Some(service_tier) = service_tier.as_str() else {
            return Err(invalid_request(
                "Anthropic Messages service_tier must be a string",
            ));
        };
        parsed.service_tier = Some(service_tier.to_string());
    }
    if let Some(speed) = object.get("speed") {
        let Some(speed) = speed.as_str() else {
            return Err(invalid_request("Anthropic Messages speed must be a string"));
        };
        parsed.speed = Some(speed.to_string());
    }
    if let Some(metadata) = object.get("metadata") {
        parsed.metadata = Some(parse_metadata(metadata)?);
    }
    if let Some(container) = object.get("container") {
        parsed.container = Some(parse_container(container)?);
    }
    let inference = |value: Option<&Value>| -> Result<Option<String>, ProviderError> {
        match value {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(_) => Err(invalid_request(
                "Anthropic Messages inference_geo must be a string or null",
            )),
        }
    };
    parsed.inference_geo =
        inference(object.get("inference_geo"))?.or(inference(object.get("inferenceGeo"))?);
    if let Some(cache_control) = object
        .get("cache_control")
        .or_else(|| object.get("cacheControl"))
    {
        parsed.cache_control = Some(parse_cache_control(cache_control)?);
    }
    if let Some(top_p) = object.get("topP") {
        let Some(value) = top_p.as_f64() else {
            return Err(invalid_request("Anthropic Messages topP must be a number"));
        };
        parsed.top_p = Some(value);
    }
    if let Some(top_k) = object.get("topK") {
        if !top_k.is_number() {
            return Err(invalid_request("Anthropic Messages topK must be a number"));
        }
        parsed.top_k = Some(top_k.clone());
    }
    if let Some(stop) = object.get("stop") {
        let Some(items) = stop.as_array() else {
            return Err(invalid_request(
                "Anthropic Messages stop must be an array of strings",
            ));
        };
        let mut sequences = Vec::with_capacity(items.len());
        for item in items {
            let Some(sequence) = item.as_str() else {
                return Err(invalid_request(
                    "Anthropic Messages stop must be an array of strings",
                ));
            };
            sequences.push(sequence.to_string());
        }
        parsed.stop = Some(sequences);
    }
    if let Some(tool_choice) = object.get("toolChoice") {
        parsed.tool_choice = Some(crate::parse_tool_choice(tool_choice)?);
    }
    Ok(parsed)
}

fn invalid_request(message: impl Into<String>) -> ProviderError {
    ProviderError::HttpStatus {
        status: 400,
        body: message.into(),
        retry_after: None,
        retryable: None,
    }
}

fn scrub_tool_call_id(id: &str) -> String {
    id.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect()
}

fn cache_control_value(ttl: Option<&str>) -> Value {
    match ttl {
        Some(ttl) => json!({"type": "ephemeral", "ttl": ttl}),
        None => json!({"type": "ephemeral"}),
    }
}

fn mark_cache_control(block: &mut Value, breakpoints: &mut Breakpoints, ttl: Option<&str>) {
    if breakpoints.take()
        && let Some(object) = block.as_object_mut()
    {
        object.insert("cache_control".to_string(), cache_control_value(ttl));
    }
}

struct HeldUpdate {
    text: String,
    cache: bool,
}

fn server_tool_result_type(name: &str) -> Option<&'static str> {
    match name {
        "web_search" => Some("web_search_tool_result"),
        "code_execution" => Some("code_execution_tool_result"),
        "web_fetch" => Some("web_fetch_tool_result"),
        _ => None,
    }
}

fn lower_server_tool_result(
    id: &str,
    name: &str,
    result: &HostedToolResult,
) -> Result<Value, ProviderError> {
    let wire_type = server_tool_result_type(name).ok_or_else(|| {
        invalid_request(format!(
            "Anthropic Messages does not know how to round-trip server tool result for {name}"
        ))
    })?;
    // Prefer the provider-owned replay payload; fall back to the result value
    // for histories constructed directly from provider events.
    let payload = result
        .native
        .as_ref()
        .and_then(|native| native.get("result"))
        .cloned()
        .unwrap_or_else(|| result.content.clone());
    Ok(json!({
        "type": wire_type,
        "tool_use_id": scrub_tool_call_id(id),
        "content": payload,
    }))
}

pub(crate) fn build_body(input: &RequestBody<'_>) -> Result<Value, ProviderError> {
    let model = input.config.model.as_str();
    let policy =
        crate::cache::validate(&input.cache, "Anthropic Messages").map_err(invalid_request)?;
    let ttl = policy.ttl.as_deref();
    let plan = crate::cache::build_plan(&input.cache, input.messages, input.tools.len());
    let mut breakpoints = Breakpoints::new(crate::cache::MAX_BREAKPOINTS);

    // Cache hints are allocated in invalidation order: tools -> system -> messages.
    let mut tools: Vec<Value> = input
        .tools
        .iter()
        .filter_map(|tool| {
            let function = tool.get("function")?;
            let name = function.get("name").and_then(Value::as_str)?;
            let description = function
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let input_schema = function
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
            Some(json!({
                "name": name,
                "description": description,
                "input_schema": input_schema,
            }))
        })
        .collect();
    if plan.tools
        && let Some(last) = tools.last_mut()
    {
        mark_cache_control(last, &mut breakpoints, ttl);
    }

    let mut system = Vec::new();
    let mut messages: Vec<Value> = Vec::new();
    let mut held: Vec<HeldUpdate> = Vec::new();
    let hold_updates = supports_native_system_updates(model);

    for (index, message) in input.messages.iter().enumerate() {
        let message_mark = plan.message(index);
        match message.role.as_str() {
            "system" => {
                let text = message.content.clone().unwrap_or_default();
                if index == 0 {
                    if !text.is_empty() {
                        let mut block = json!({"type": "text", "text": text});
                        if plan.system.first().copied().unwrap_or(false) {
                            mark_cache_control(&mut block, &mut breakpoints, ttl);
                        }
                        system.push(block);
                    }
                    continue;
                }
                if splits_local_tool_results(input.messages, index) {
                    return Err(invalid_request(
                        "Anthropic Messages system updates cannot split a local tool call from its tool result",
                    ));
                }
                let cache = message_mark == MessageMark::Text;
                if hold_updates {
                    held.push(HeldUpdate { text, cache });
                } else {
                    let mut block = json!({"type": "text", "text": wrap_system_update(&text)});
                    if cache {
                        mark_cache_control(&mut block, &mut breakpoints, ttl);
                    }
                    append_to_user_turn(&mut messages, block);
                }
            }
            "user" => {
                let mut blocks = Vec::new();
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
                if !text.trim().is_empty() {
                    let mut block = json!({"type": "text", "text": text});
                    if message_mark == MessageMark::Text {
                        mark_cache_control(&mut block, &mut breakpoints, ttl);
                    }
                    blocks.push(block);
                }
                for image in &message.images {
                    blocks.push(lower_image_part(image, input.config)?);
                }
                if message_mark == MessageMark::Media
                    && !message.images.is_empty()
                    && let Some(last) = blocks.last_mut()
                {
                    mark_cache_control(last, &mut breakpoints, ttl);
                }
                if !blocks.is_empty() {
                    messages.push(json!({"role": "user", "content": blocks}));
                }
            }
            "assistant" => {
                let mut blocks = Vec::new();
                if let Some(compaction) = &message.compaction {
                    if compaction.provider != input.config.mode {
                        return Err(invalid_request(
                            "Compaction state must be replayed to its originating provider and API",
                        ));
                    }
                    // Summary compaction carries `text: string | null`; null
                    // marks a provider-failed checkpoint and replays verbatim.
                    blocks.push(json!({
                        "type": "compaction",
                        "content": compaction.text,
                    }));
                }
                for part in &message.reasoning {
                    if let Some(block) = lower_reasoning_block(part, input.config) {
                        blocks.push(block);
                    }
                }
                let mut server_blocks = Vec::new();
                let mut client_blocks = Vec::new();
                if let Some(calls) = &message.tool_calls {
                    for call in calls {
                        let arguments = call.function.arguments.trim();
                        let tool_input = if arguments.is_empty() {
                            json!({})
                        } else {
                            serde_json::from_str::<Value>(arguments).unwrap_or_else(|_| json!({}))
                        };
                        if call.provider_executed {
                            server_blocks.push(json!({
                                "type": "server_tool_use",
                                "id": scrub_tool_call_id(&call.id),
                                "name": call.function.name,
                                "input": tool_input,
                            }));
                            if let Some(result) = &call.hosted_result {
                                server_blocks.push(lower_server_tool_result(
                                    &call.id,
                                    &call.function.name,
                                    result,
                                )?);
                            }
                            continue;
                        }
                        client_blocks.push(json!({
                            "type": "tool_use",
                            "id": scrub_tool_call_id(&call.id),
                            "name": call.function.name,
                            "input": tool_input,
                        }));
                    }
                }
                blocks.extend(server_blocks);
                if let Some(text) = message.content.as_deref()
                    && !text.trim().is_empty()
                {
                    let mut block = json!({"type": "text", "text": text});
                    if message_mark == MessageMark::Text {
                        mark_cache_control(&mut block, &mut breakpoints, ttl);
                    }
                    blocks.push(block);
                }
                if message_mark == MessageMark::Tool
                    && let Some(last) = client_blocks.last_mut()
                {
                    mark_cache_control(last, &mut breakpoints, ttl);
                }
                blocks.extend(client_blocks);
                if !blocks.is_empty() {
                    release_held(&mut messages, &mut held, &mut breakpoints, ttl);
                    messages.push(json!({"role": "assistant", "content": blocks}));
                }
            }
            "tool" => {
                let id = scrub_tool_call_id(message.tool_call_id.as_deref().unwrap_or_default());
                let content = message.content.clone().unwrap_or_default();
                let mut block = json!({
                    "type": "tool_result",
                    "tool_use_id": id,
                    "content": content,
                });
                if message_mark == MessageMark::Tool {
                    mark_cache_control(&mut block, &mut breakpoints, ttl);
                }
                let merge = messages.last().is_some_and(|previous| {
                    previous.get("role").and_then(Value::as_str) == Some("user")
                        && previous
                            .get("content")
                            .and_then(Value::as_array)
                            .is_some_and(|blocks| {
                                !blocks.is_empty()
                                    && blocks.iter().all(|block| {
                                        block.get("type").and_then(Value::as_str)
                                            == Some("tool_result")
                                    })
                            })
                });
                if merge
                    && let Some(previous) = messages.last_mut()
                    && let Some(content) = previous.get_mut("content").and_then(Value::as_array_mut)
                {
                    content.push(block);
                } else {
                    messages.push(json!({"role": "user", "content": [block]}));
                }
            }
            _ => {}
        }
    }
    release_held(&mut messages, &mut held, &mut breakpoints, ttl);
    let _ = breakpoints.dropped();

    let options = parse_native_options(input.native)?;
    let session_effort = input
        .effort
        .map(str::trim)
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("inherit"));
    let mut effort = options.effort.clone().or_else(|| {
        options
            .output_config
            .as_ref()
            .and_then(|(effort, _)| effort.clone())
    });
    let output_format = options
        .output_config
        .as_ref()
        .and_then(|(_, format)| format.clone());
    let mut thinking = options.thinking.clone();
    if thinking.is_none() {
        if let Some(effort_value) = session_effort {
            if supports_adaptive_thinking(model) {
                thinking = Some(AnthropicThinking::Adaptive {
                    display: Some("summarized".to_string()),
                    block_binding: None,
                });
                if effort.is_none() {
                    effort = Some(effort_value.to_string());
                }
            } else if manual_thinking_model(model) {
                thinking = Some(AnthropicThinking::Enabled {
                    budget_tokens: json!(16_000),
                    display: None,
                    block_binding: None,
                });
                if is_opus_4_5(model) && effort.is_none() {
                    effort = Some(effort_value.to_string());
                }
            } else if supports_effort_updates(model) && effort.is_none() {
                effort = Some(effort_value.to_string());
            }
        }
    } else if thinking.as_ref().is_some_and(|thinking| !thinking.is_off())
        && effort.is_none()
        && supports_adaptive_thinking(model)
        && let Some(effort_value) = session_effort
    {
        effort = Some(effort_value.to_string());
    }
    if let Some(AnthropicThinking::Enabled { budget_tokens, .. }) = &mut thinking
        && let Some(budget) = budget_tokens.as_f64()
    {
        let max_tokens = input.max_tokens as f64;
        if budget > max_tokens / 2.0 {
            let fitted = (max_tokens / 2.0).floor().max(1024.0) as u64;
            *budget_tokens = json!(fitted);
        }
    }
    if supports_thinking_block_binding(model)
        && !thinking.as_ref().is_some_and(AnthropicThinking::is_off)
    {
        let thinking = thinking.get_or_insert_with(|| AnthropicThinking::Adaptive {
            display: None,
            block_binding: None,
        });
        let slot = match thinking {
            AnthropicThinking::Enabled { block_binding, .. }
            | AnthropicThinking::Adaptive { block_binding, .. } => block_binding,
            AnthropicThinking::Disabled | AnthropicThinking::BetweenTools => unreachable!(),
        };
        let mut binding = Map::new();
        binding.insert("prefix_mismatch_behavior".to_string(), json!("drop_block"));
        if let Some(existing) = slot.take()
            && let Value::Object(existing) = existing
        {
            for (key, value) in existing {
                binding.insert(key, value);
            }
        }
        *slot = Some(Value::Object(binding));
    }
    let output_config = if effort.is_some() || output_format.is_some() {
        let mut value = Map::new();
        if let Some(effort) = effort {
            value.insert("effort".to_string(), json!(effort));
        }
        if let Some(format) = output_format {
            value.insert("format".to_string(), format);
        }
        Some(Value::Object(value))
    } else {
        None
    };

    let mut body = options.passthrough.clone();
    body.insert("model".to_string(), json!(model));
    if !system.is_empty() {
        body.insert("system".to_string(), Value::Array(system));
    }
    body.insert("messages".to_string(), Value::Array(messages));
    if !tools.is_empty() {
        body.insert("tools".to_string(), Value::Array(tools));
        if let Some(tool_choice) = &options.tool_choice {
            body.insert("tool_choice".to_string(), lower_tool_choice(tool_choice));
        }
    }
    body.insert("stream".to_string(), json!(true));
    body.insert("max_tokens".to_string(), json!(input.max_tokens));
    body.insert("temperature".to_string(), json!(input.temperature));
    if let Some(top_p) = options.top_p {
        let top_p = if top_p.fract() == 0.0 && top_p.abs() <= 9_007_199_254_740_992.0 {
            json!(top_p as i64)
        } else {
            json!(top_p)
        };
        body.insert("top_p".to_string(), top_p);
    }
    if let Some(top_k) = options.top_k {
        body.insert("top_k".to_string(), top_k);
    }
    if let Some(stop) = options.stop {
        body.insert("stop_sequences".to_string(), json!(stop));
    }
    if let Some(thinking) = thinking {
        body.insert("thinking".to_string(), thinking.to_value());
    }
    if let Some(output_config) = output_config {
        body.insert("output_config".to_string(), output_config);
    }
    if let Some(context_management) = options.context_management {
        body.insert("context_management".to_string(), context_management);
    }
    if let Some(service_tier) = options.service_tier {
        body.insert("service_tier".to_string(), json!(service_tier));
    }
    if let Some(speed) = options.speed {
        body.insert("speed".to_string(), json!(speed));
    }
    if let Some(metadata) = options.metadata {
        body.insert("metadata".to_string(), metadata);
    }
    if let Some(container) = options.container {
        body.insert("container".to_string(), container);
    }
    if let Some(inference_geo) = options.inference_geo {
        body.insert("inference_geo".to_string(), json!(inference_geo));
    }
    if let Some(cache_control) = options.cache_control {
        body.insert("cache_control".to_string(), cache_control);
    }
    Ok(Value::Object(body))
}

fn splits_local_tool_results(messages: &[ChatMessage], index: usize) -> bool {
    let mut pending = std::collections::HashSet::new();
    for message in &messages[..index] {
        match message.role.as_str() {
            "assistant" => {
                if let Some(calls) = &message.tool_calls {
                    for call in calls {
                        if !call.provider_executed {
                            pending.insert(call.id.clone());
                        }
                    }
                }
            }
            "tool" => {
                if let Some(id) = &message.tool_call_id {
                    pending.remove(id);
                }
            }
            _ => {}
        }
    }
    !pending.is_empty()
}

fn accepts_native_system_after(messages: &[Value]) -> bool {
    let Some(last) = messages
        .iter()
        .rev()
        .find(|message| message.get("role").and_then(Value::as_str) != Some("system"))
    else {
        return false;
    };
    match last.get("role").and_then(Value::as_str) {
        Some("user") => true,
        Some("assistant") => {
            last.get("content")
                .and_then(Value::as_array)
                .and_then(|blocks| blocks.last())
                .and_then(|block| block.get("type"))
                .and_then(Value::as_str)
                == Some("server_tool_use")
        }
        _ => false,
    }
}

fn append_to_user_turn(messages: &mut Vec<Value>, block: Value) {
    if let Some(last) = messages.last_mut()
        && last.get("role").and_then(Value::as_str) == Some("user")
        && let Some(content) = last.get_mut("content").and_then(Value::as_array_mut)
    {
        content.push(block);
        return;
    }
    messages.push(json!({"role": "user", "content": [block]}));
}

fn release_held(
    messages: &mut Vec<Value>,
    held: &mut Vec<HeldUpdate>,
    breakpoints: &mut Breakpoints,
    ttl: Option<&str>,
) {
    let native = accepts_native_system_after(messages);
    for update in held.drain(..) {
        if native {
            let mut block = json!({"type": "text", "text": update.text});
            if update.cache {
                mark_cache_control(&mut block, breakpoints, ttl);
            }
            messages.push(json!({
                "role": "system",
                "content": [block],
            }));
        } else {
            let mut block = json!({"type": "text", "text": wrap_system_update(&update.text)});
            if update.cache {
                mark_cache_control(&mut block, breakpoints, ttl);
            }
            append_to_user_turn(messages, block);
        }
    }
}

#[derive(Default)]
struct AnthropicMediaOptions {
    file_id: Option<String>,
    title: Option<String>,
    context: Option<String>,
    citations: Option<Value>,
    transformations: Option<Value>,
}

fn decode_anthropic_media_options(
    image: &ImagePart,
    config: &ProviderConfig,
) -> Result<AnthropicMediaOptions, ProviderError> {
    let key = crate::metadata_key(ProviderProtocol::AnthropicMessages, config);
    let Some(native) = image
        .native
        .as_ref()
        .filter(|native| native.can_replay(config, &key))
        .and_then(|native| native.native.as_ref())
        .and_then(Value::as_object)
    else {
        return Ok(AnthropicMediaOptions::default());
    };
    let invalid = || invalid_request("Anthropic Messages media options are invalid");
    let optional_string = |field: &str| -> Result<Option<String>, ProviderError> {
        match native.get(field) {
            None => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(_) => Err(invalid()),
        }
    };
    let options = AnthropicMediaOptions {
        file_id: optional_string("file_id")?,
        title: optional_string("title")?,
        context: optional_string("context")?,
        citations: match native.get("citations") {
            None => None,
            Some(Value::Object(citations)) => {
                let enabled = citations
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .ok_or_else(invalid)?;
                Some(json!({"enabled": enabled}))
            }
            Some(_) => return Err(invalid()),
        },
        transformations: match native.get("transformations") {
            None => None,
            Some(Value::Object(transformations)) => {
                let oversized = match transformations.get("oversized_image") {
                    None => None,
                    Some(Value::String(value))
                        if matches!(value.as_str(), "downsize" | "error") =>
                    {
                        Some(value.clone())
                    }
                    Some(_) => return Err(invalid()),
                };
                let mut value = Map::new();
                if let Some(oversized) = oversized {
                    value.insert("oversized_image".to_string(), json!(oversized));
                }
                Some(Value::Object(value))
            }
            Some(_) => return Err(invalid()),
        },
    };
    Ok(options)
}

fn is_http_url(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn lower_image_part(image: &ImagePart, config: &ProviderConfig) -> Result<Value, ProviderError> {
    let inline_required = || {
        invalid_request(
            "Anthropic Messages requires inline media (bytes or base64); url sources must be materialized first",
        )
    };
    let mime_original = crate::image_effective_mime(image)
        .filter(|mime| !mime.trim().is_empty())
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let mime = mime_original.to_ascii_lowercase();

    if mime.starts_with("video/") {
        let source = if let Some((_, data)) = crate::image_inline_parts(image) {
            json!({"type": "base64", "media_type": mime, "data": data})
        } else if let Some(url) = crate::image_remote_url(image) {
            if url.contains("://") {
                json!({"type": "url", "url": url})
            } else {
                json!({"type": "file", "file_id": url})
            }
        } else {
            return Err(inline_required());
        };
        return Ok(json!({"type": "video", "source": source}));
    }

    let options = decode_anthropic_media_options(image, config)?;
    let image_block = |source: Value| {
        let mut block = json!({"type": "image", "source": source});
        if let Some(transformations) = &options.transformations {
            block["transformations"] = transformations.clone();
        }
        block
    };
    let document_block = |source: Value| {
        let mut block = json!({"type": "document", "source": source});
        if let Some(title) = options
            .title
            .as_deref()
            .or_else(|| (!image.note.is_empty()).then_some(image.note.as_str()))
        {
            block["title"] = json!(title);
        }
        if let Some(context) = &options.context {
            block["context"] = json!(context);
        }
        if let Some(citations) = &options.citations {
            block["citations"] = citations.clone();
        }
        block
    };

    if let Some(file_id) = &options.file_id {
        let source = json!({"type": "file", "file_id": file_id});
        return Ok(if mime.starts_with("image/") {
            image_block(source)
        } else {
            document_block(source)
        });
    }

    if let Some(url) = crate::image_remote_url(image) {
        let trimmed = url.trim();
        if is_http_url(trimmed) {
            if mime == "application/pdf" {
                return Ok(document_block(json!({"type": "url", "url": trimmed})));
            }
            if mime.starts_with("image/") {
                return Ok(image_block(json!({"type": "url", "url": trimmed})));
            }
        }
        return Err(inline_required());
    }

    let Some((_, data)) = crate::image_inline_parts(image) else {
        return Err(inline_required());
    };
    if mime == "text/plain" {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&data)
            .map_err(|_| invalid_request("Anthropic Messages inline media is not valid base64"))?;
        let text = String::from_utf8_lossy(&decoded).to_string();
        return Ok(document_block(json!({
            "type": "text",
            "media_type": "text/plain",
            "data": text,
        })));
    }
    if mime == "application/pdf" {
        return Ok(document_block(json!({
            "type": "base64",
            "media_type": "application/pdf",
            "data": data,
        })));
    }
    if mime.starts_with("image/") {
        return Ok(image_block(json!({
            "type": "base64",
            "media_type": mime_original,
            "data": data,
        })));
    }
    Err(invalid_request(format!(
        "Anthropic Messages does not support media type {mime_original}"
    )))
}

// =============================================================================
// Stream Parsing
// =============================================================================

pub(crate) fn accepts_sse_frame(event_name: &str, data: &str) -> bool {
    let name = if event_name.is_empty() {
        "message"
    } else {
        event_name
    };
    if !SSE_EVENT_NAMES.contains(&name) {
        return false;
    }
    if data.is_empty() || data == "null" || data == ": keepalive" {
        return false;
    }
    if data == "[DONE]" && name == "message" {
        return false;
    }
    true
}

fn invalid_output(message: impl Into<String>) -> ProviderError {
    ProviderError::InvalidOutput {
        message: message.into(),
        status: Some(200),
    }
}

fn invalid_stream_event() -> ProviderError {
    invalid_output("Invalid anthropic/messages stream event")
}

fn valid_iteration_usage(object: &Map<String, Value>) -> bool {
    for key in [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ] {
        if let Some(value) = object.get(key)
            && !value.is_null()
            && !value.is_number()
        {
            return false;
        }
    }
    if let Some(output) = object.get("output_tokens")
        && !output.is_number()
    {
        return false;
    }
    if let Some(tool_use) = object.get("server_tool_use")
        && !tool_use.is_null()
    {
        let Some(tool_use) = tool_use.as_object() else {
            return false;
        };
        if let Some(requests) = tool_use.get("web_search_requests")
            && !requests.is_number()
        {
            return false;
        }
    }
    if let Some(details) = object.get("output_tokens_details")
        && !details.is_null()
    {
        let Some(details) = details.as_object() else {
            return false;
        };
        if let Some(thinking) = details.get("thinking_tokens")
            && !thinking.is_number()
        {
            return false;
        }
    }
    true
}

fn valid_usage(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    if !valid_iteration_usage(object) {
        return false;
    }
    if let Some(iterations) = object.get("iterations") {
        let Some(iterations) = iterations.as_array() else {
            return false;
        };
        if !iterations
            .iter()
            .all(|item| item.as_object().is_some_and(valid_iteration_usage))
        {
            return false;
        }
    }
    true
}

fn valid_stream_block(block: &Value) -> bool {
    let Some(object) = block.as_object() else {
        return false;
    };
    if !object.get("type").is_some_and(Value::is_string) {
        return false;
    }
    for key in [
        "id",
        "name",
        "text",
        "thinking",
        "signature",
        "data",
        "tool_use_id",
    ] {
        if let Some(value) = object.get(key)
            && !value.is_string()
        {
            return false;
        }
    }
    true
}

fn valid_stream_delta(delta: &Value) -> bool {
    let Some(object) = delta.as_object() else {
        return false;
    };
    for key in ["type", "text", "thinking", "partial_json", "signature"] {
        if let Some(value) = object.get(key)
            && !value.is_string()
        {
            return false;
        }
    }
    for key in ["content", "stop_reason", "stop_sequence"] {
        if let Some(value) = object.get(key)
            && !value.is_null()
            && !value.is_string()
        {
            return false;
        }
    }
    if let Some(details) = object.get("stop_details")
        && !details.is_null()
    {
        let Some(details) = details.as_object() else {
            return false;
        };
        for key in ["category", "explanation"] {
            if let Some(value) = details.get(key)
                && !value.is_null()
                && !value.is_string()
            {
                return false;
            }
        }
    }
    true
}

#[derive(Default)]
struct UsageBreakdown {
    non_cached: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
    output: Option<u64>,
    reasoning: Option<u64>,
    context_tokens: Option<u64>,
    cost: Option<f64>,
    cache_ttl: Option<String>,
}

fn token(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64)
}

fn sum_tokens(values: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    let mut any = false;
    let mut sum = 0u64;
    for value in values.flatten() {
        any = true;
        sum = sum.saturating_add(value);
    }
    any.then_some(sum)
}

fn parse_usage_snapshot(usage: &Value) -> UsageBreakdown {
    let iteration_items = usage
        .get("iterations")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty());
    let context_tokens = iteration_items
        .and_then(|items| items.last())
        .and_then(Value::as_object)
        .filter(|last| {
            matches!(
                last.get("type").and_then(Value::as_str),
                Some("message" | "fallback_message")
            )
        })
        .and_then(|last| {
            sum_tokens(
                [
                    token(last.get("input_tokens")),
                    token(last.get("cache_read_input_tokens")),
                    token(last.get("cache_creation_input_tokens")),
                ]
                .into_iter(),
            )
        });
    let iterations: Vec<&Value> = iteration_items
        .map(|items| items.iter().collect())
        .unwrap_or_else(|| vec![usage]);
    let non_cached = sum_tokens(
        iterations
            .iter()
            .map(|item| token(item.get("input_tokens"))),
    );
    let cache_read = sum_tokens(
        iterations
            .iter()
            .map(|item| token(item.get("cache_read_input_tokens"))),
    );
    let cache_write = sum_tokens(
        iterations
            .iter()
            .map(|item| token(item.get("cache_creation_input_tokens"))),
    );
    let output = sum_tokens(
        iterations
            .iter()
            .map(|item| token(item.get("output_tokens"))),
    );
    let reasoning = sum_tokens(
        iterations
            .iter()
            .map(|item| token(item.pointer("/output_tokens_details/thinking_tokens"))),
    );
    UsageBreakdown {
        non_cached,
        cache_read,
        cache_write,
        output,
        reasoning,
        context_tokens,
        cost: crate::usage_provider_cost(usage),
        cache_ttl: usage_cache_ttl(usage),
    }
}

fn merge_usage(
    left: Option<UsageBreakdown>,
    right: Option<UsageBreakdown>,
) -> Option<UsageBreakdown> {
    match (left, right) {
        (None, right) => right,
        (left, None) => left,
        (Some(left), Some(right)) => Some(UsageBreakdown {
            non_cached: right.non_cached.or(left.non_cached),
            cache_read: right.cache_read.or(left.cache_read),
            cache_write: right.cache_write.or(left.cache_write),
            output: right.output.or(left.output),
            reasoning: right.reasoning.or(left.reasoning),
            context_tokens: right.context_tokens.or(left.context_tokens),
            cost: right.cost.or(left.cost),
            cache_ttl: right.cache_ttl.or(left.cache_ttl),
        }),
    }
}

impl UsageBreakdown {
    fn into_usage(self) -> Usage {
        let non_cached = self.non_cached.unwrap_or(0);
        let cache_read = self.cache_read.unwrap_or(0);
        let cache_write = self.cache_write.unwrap_or(0);
        let input_tokens = non_cached
            .saturating_add(cache_read)
            .saturating_add(cache_write);
        let output_tokens = self.output.unwrap_or(0);
        Usage {
            context_tokens: self.context_tokens,
            input_tokens,
            cached_tokens: cache_read,
            cache_write_tokens: cache_write,
            output_tokens,
            reasoning_tokens: self.reasoning.unwrap_or(0),
            total_tokens: input_tokens.saturating_add(output_tokens),
            cost: self.cost.unwrap_or(0.0),
            cost_from_provider: self.cost.is_some(),
            cache_ttl: self.cache_ttl,
        }
    }
}

enum BlockState {
    Text,
    Thinking {
        signature: Option<String>,
        signature_streamed: bool,
    },
    Tool {
        id: String,
        name: String,
        raw: String,
        provider_executed: bool,
    },
}

pub(crate) struct AnthropicStreamParser {
    provider: String,
    usage: Option<UsageBreakdown>,
    blocks: BTreeMap<u64, BlockState>,
    compactions: BTreeMap<u64, Option<String>>,
    pending_finish: Option<String>,
}

impl Default for AnthropicStreamParser {
    fn default() -> Self {
        Self::new("anthropic")
    }
}

impl AnthropicStreamParser {
    pub(crate) fn new(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            usage: None,
            blocks: BTreeMap::new(),
            compactions: BTreeMap::new(),
            pending_finish: None,
        }
    }

    fn merge_usage(&mut self, usage: UsageBreakdown) {
        self.usage = merge_usage(self.usage.take(), Some(usage));
    }

    fn event_index(event: &Map<String, Value>) -> Option<u64> {
        event.get("index").and_then(Value::as_u64)
    }

    fn validate_event(event: &Map<String, Value>) -> Result<(), ProviderError> {
        if let Some(index) = event.get("index")
            && !index.is_number()
        {
            return Err(invalid_stream_event());
        }
        if let Some(message) = event.get("message") {
            let Some(message) = message.as_object() else {
                return Err(invalid_stream_event());
            };
            if let Some(usage) = message.get("usage")
                && !valid_usage(usage)
            {
                return Err(invalid_stream_event());
            }
        }
        if let Some(usage) = event.get("usage")
            && !valid_usage(usage)
        {
            return Err(invalid_stream_event());
        }
        if let Some(error) = event.get("error") {
            let Some(error) = error.as_object() else {
                return Err(invalid_stream_event());
            };
            for key in ["type", "message"] {
                if let Some(value) = error.get(key)
                    && !value.is_string()
                {
                    return Err(invalid_stream_event());
                }
            }
        }
        Ok(())
    }

    pub(crate) fn parse_event(&mut self, data: &str) -> Result<Vec<ProviderEvent>, ProviderError> {
        let value: Value = serde_json::from_str(data)?;
        let Some(event) = value.as_object() else {
            return Err(invalid_stream_event());
        };
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(invalid_stream_event)?;
        Self::validate_event(event)?;
        if !SSE_EVENT_NAMES.contains(&kind) {
            return Ok(Vec::new());
        }
        if kind != "content_block_start"
            && let Some(block) = event.get("content_block")
            && !valid_stream_block(block)
        {
            return Err(invalid_stream_event());
        }
        if kind != "content_block_delta"
            && let Some(delta) = event.get("delta")
            && !valid_stream_delta(delta)
        {
            return Err(invalid_stream_event());
        }
        match kind {
            "message_start" => {
                if let Some(usage) = event
                    .get("message")
                    .and_then(Value::as_object)
                    .and_then(|message| message.get("usage"))
                {
                    self.merge_usage(parse_usage_snapshot(usage));
                }
                Ok(Vec::new())
            }
            "content_block_start" => self.on_content_block_start(event),
            "content_block_delta" => self.on_content_block_delta(event),
            "content_block_stop" => self.on_content_block_stop(event),
            "message_delta" => {
                let Some(delta) = event.get("delta") else {
                    return Err(invalid_stream_event());
                };
                if !valid_stream_delta(delta) {
                    return Err(invalid_stream_event());
                }
                if let Some(usage) = event.get("usage") {
                    self.merge_usage(parse_usage_snapshot(usage));
                }
                if let Some(stop_reason) = delta.get("stop_reason").and_then(Value::as_str) {
                    self.pending_finish = Some(stop_reason.to_string());
                }
                Ok(Vec::new())
            }
            "message_stop" => self.on_message_stop(),
            "error" => {
                let error = event.get("error").and_then(Value::as_object);
                let error_type = error
                    .and_then(|error| error.get("type"))
                    .and_then(Value::as_str);
                let error_message = error
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str);
                let message = match (error_type, error_message) {
                    (Some(kind), Some(message)) => format!("{kind}: {message}"),
                    (_, Some(message)) => message.to_string(),
                    (Some(kind), _) => kind.to_string(),
                    (None, None) => "Anthropic Messages stream error".to_string(),
                };
                Err(ProviderError::Stream {
                    message,
                    retry_after: crate::RetryAfter::from_value(&value),
                })
            }
            _ => Ok(Vec::new()),
        }
    }

    fn on_content_block_start(
        &mut self,
        event: &Map<String, Value>,
    ) -> Result<Vec<ProviderEvent>, ProviderError> {
        let block = event
            .get("content_block")
            .and_then(Value::as_object)
            .filter(|block| block.get("type").is_some_and(Value::is_string))
            .ok_or_else(invalid_stream_event)?;
        let block_type = block
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if block_type == "compaction" {
            let index = Self::event_index(event).ok_or_else(invalid_stream_event)?;
            let content = match block.get("content") {
                Some(Value::Null) => None,
                Some(Value::String(text)) => Some(text.clone()),
                _ => return Err(invalid_stream_event()),
            };
            self.compactions.insert(index, content);
            return Ok(Vec::new());
        }
        if !STREAM_BLOCK_TYPES.contains(&block_type)
            && !SERVER_TOOL_RESULT_TYPES.contains(&block_type)
        {
            return Ok(Vec::new());
        }
        if !valid_stream_block(&Value::Object(block.clone())) {
            return Err(invalid_stream_event());
        }
        if block_type == "tool_use" || block_type == "server_tool_use" {
            let Some(index) = Self::event_index(event) else {
                return Err(invalid_output(format!(
                    "Anthropic {block_type} missing index"
                )));
            };
            let Some(id) = block
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            else {
                return Err(invalid_output(format!(
                    "Anthropic tool_use missing id at index {index}"
                )));
            };
            let provider_executed = block_type == "server_tool_use";
            let name = block
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let initial = match block.get("input") {
                None => None,
                Some(Value::Object(map)) if map.is_empty() => None,
                Some(value) => Some(js_json(value)),
            };
            self.blocks.insert(
                index,
                BlockState::Tool {
                    id: id.to_string(),
                    name: name.clone(),
                    raw: initial.unwrap_or_default(),
                    provider_executed,
                },
            );
            return Ok(vec![ProviderEvent::ToolCall {
                index: index as usize,
                id: Some(id.to_string()),
                name: Some(name),
                arguments: None,
                provider_executed,
            }]);
        }
        if SERVER_TOOL_RESULT_TYPES.contains(&block_type) {
            let name = match block_type {
                "web_search_tool_result" => "web_search",
                "code_execution_tool_result" => "code_execution",
                "web_fetch_tool_result" => "web_fetch",
                _ => unreachable!(),
            };
            let content = block.get("content").cloned().unwrap_or(Value::Null);
            let is_error = content
                .as_object()
                .and_then(|content| content.get("type"))
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.ends_with("_tool_result_error"));
            let native = json!({"blockType": block_type, "result": content});
            return Ok(vec![ProviderEvent::ToolResult {
                id: block
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                name: name.to_string(),
                content: Box::new(content),
                is_error,
                result_type: None,
                native: Some(Box::new(native)),
            }]);
        }
        if block_type == "text" {
            let index = Self::event_index(event).unwrap_or(0);
            self.blocks.insert(index, BlockState::Text);
            let text = block
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !text.is_empty() {
                return Ok(vec![ProviderEvent::Text(text.to_string())]);
            }
            return Ok(Vec::new());
        }
        if block_type == "thinking" {
            let index = Self::event_index(event).unwrap_or(0);
            let signature = block
                .get("signature")
                .and_then(Value::as_str)
                .map(str::to_string);
            self.blocks.insert(
                index,
                BlockState::Thinking {
                    signature: signature.clone(),
                    signature_streamed: false,
                },
            );
            let mut events = vec![ProviderEvent::ReasoningStart {
                native: signature.map(|signature| json!({"signature": signature})),
            }];
            let thinking = block
                .get("thinking")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !thinking.is_empty() {
                events.push(ProviderEvent::Reasoning(thinking.to_string()));
            }
            return Ok(events);
        }
        if block_type == "redacted_thinking" {
            let Some(data) = block.get("data").and_then(Value::as_str) else {
                return Ok(Vec::new());
            };
            let index = Self::event_index(event).unwrap_or(0);
            self.blocks.insert(
                index,
                BlockState::Thinking {
                    signature: None,
                    signature_streamed: false,
                },
            );
            return Ok(vec![ProviderEvent::ReasoningStart {
                native: Some(json!({"redactedData": data})),
            }]);
        }
        Ok(Vec::new())
    }

    fn on_content_block_delta(
        &mut self,
        event: &Map<String, Value>,
    ) -> Result<Vec<ProviderEvent>, ProviderError> {
        let Some(delta) = event.get("delta").and_then(Value::as_object) else {
            return Err(invalid_stream_event());
        };
        let delta_type = delta.get("type").and_then(Value::as_str);
        if let Some(delta_type) = delta_type
            && !STREAM_DELTA_TYPES.contains(&delta_type)
        {
            return Ok(Vec::new());
        }
        if !valid_stream_delta(&Value::Object(delta.clone())) {
            return Err(invalid_stream_event());
        }
        let index = Self::event_index(event);
        match delta_type {
            Some("text_delta") => {
                let text = delta
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let index = index.unwrap_or(0);
                if !text.is_empty()
                    && self
                        .blocks
                        .get(&index)
                        .is_some_and(|block| matches!(block, BlockState::Text))
                {
                    return Ok(vec![ProviderEvent::Text(text.to_string())]);
                }
                Ok(Vec::new())
            }
            Some("thinking_delta") => {
                let thinking = delta
                    .get("thinking")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let index = index.unwrap_or(0);
                if !thinking.is_empty()
                    && self
                        .blocks
                        .get(&index)
                        .is_some_and(|block| matches!(block, BlockState::Thinking { .. }))
                {
                    return Ok(vec![ProviderEvent::Reasoning(thinking.to_string())]);
                }
                Ok(Vec::new())
            }
            Some("signature_delta") => {
                let index = index.unwrap_or(0);
                let signature = delta
                    .get("signature")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if let Some(BlockState::Thinking {
                    signature: stored,
                    signature_streamed,
                }) = self.blocks.get_mut(&index)
                {
                    if *signature_streamed {
                        match stored {
                            Some(existing) => existing.push_str(signature),
                            None => *stored = Some(signature.to_string()),
                        }
                    } else {
                        *stored = Some(signature.to_string());
                        *signature_streamed = true;
                    }
                }
                Ok(Vec::new())
            }
            Some("input_json_delta") => {
                let partial = delta
                    .get("partial_json")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let Some(index) = index else {
                    return Ok(Vec::new());
                };
                if partial.is_empty() {
                    return Ok(Vec::new());
                }
                let Some(BlockState::Tool {
                    raw,
                    provider_executed,
                    ..
                }) = self.blocks.get_mut(&index)
                else {
                    return Ok(Vec::new());
                };
                let provider_executed = *provider_executed;
                raw.push_str(partial);
                Ok(vec![ProviderEvent::ToolCall {
                    index: index as usize,
                    id: None,
                    name: None,
                    arguments: Some(partial.to_string()),
                    provider_executed,
                }])
            }
            Some("compaction_delta") => {
                let Some(index) = index else {
                    return Err(invalid_output(
                        "Compaction delta is missing its block or content",
                    ));
                };
                if !self.compactions.contains_key(&index) {
                    return Err(invalid_output(
                        "Compaction delta is missing its block or content",
                    ));
                }
                let Some(content) = delta.get("content") else {
                    return Err(invalid_output(
                        "Compaction delta is missing its block or content",
                    ));
                };
                let content = match content {
                    Value::Null => None,
                    Value::String(text) => Some(text.clone()),
                    _ => return Err(invalid_stream_event()),
                };
                self.compactions.insert(index, content);
                Ok(Vec::new())
            }
            _ => Ok(Vec::new()),
        }
    }

    fn on_content_block_stop(
        &mut self,
        event: &Map<String, Value>,
    ) -> Result<Vec<ProviderEvent>, ProviderError> {
        let Some(index) = Self::event_index(event) else {
            return Ok(Vec::new());
        };
        if let Some(text) = self.compactions.remove(&index) {
            return Ok(vec![ProviderEvent::Compaction {
                provider: self.provider.clone(),
                id: None,
                text,
                encrypted: None,
            }]);
        }
        match self.blocks.remove(&index) {
            Some(BlockState::Thinking { signature, .. }) => Ok(vec![ProviderEvent::ReasoningEnd {
                native: signature.map(|signature| json!({"signature": signature})),
                text: None,
            }]),
            Some(BlockState::Tool {
                id,
                name,
                raw,
                provider_executed,
            }) => {
                let arguments = if provider_executed {
                    if raw.trim().is_empty() {
                        "{}".to_string()
                    } else {
                        serde_json::from_str::<Value>(&raw).map_err(|_| {
                            invalid_output(format!(
                                "Invalid JSON input for anthropic-messages tool call {name}"
                            ))
                        })?;
                        raw
                    }
                } else {
                    raw
                };
                Ok(vec![ProviderEvent::ToolCallFinal {
                    index: index as usize,
                    id: Some(id),
                    name: Some(name),
                    arguments,
                    header: None,
                    provider_executed,
                }])
            }
            _ => Ok(Vec::new()),
        }
    }

    fn on_message_stop(&mut self) -> Result<Vec<ProviderEvent>, ProviderError> {
        if !self.compactions.is_empty() {
            return Err(invalid_output(
                "Response ended with an incomplete compaction block",
            ));
        }
        let mut events = Vec::new();
        let open: Vec<(u64, BlockState)> = std::mem::take(&mut self.blocks).into_iter().collect();
        for (index, block) in open {
            match block {
                BlockState::Thinking { signature, .. } => {
                    events.push(ProviderEvent::ReasoningEnd {
                        native: signature.map(|signature| json!({"signature": signature})),
                        text: None,
                    });
                }
                BlockState::Tool {
                    id,
                    name,
                    raw,
                    provider_executed,
                } => {
                    let arguments = if provider_executed && !raw.trim().is_empty() {
                        serde_json::from_str::<Value>(&raw).map_err(|_| {
                            invalid_output(format!(
                                "Invalid JSON input for anthropic-messages tool call {name}"
                            ))
                        })?;
                        raw
                    } else if provider_executed {
                        "{}".to_string()
                    } else {
                        raw
                    };
                    events.push(ProviderEvent::ToolCallFinal {
                        index: index as usize,
                        id: Some(id),
                        name: Some(name),
                        arguments,
                        header: None,
                        provider_executed,
                    });
                }
                BlockState::Text => {}
            }
        }
        if let Some(usage) = self.usage.take() {
            events.push(ProviderEvent::Usage(usage.into_usage()));
        }
        events.push(ProviderEvent::Done {
            finish_reason: self.pending_finish.take(),
        });
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use futures_util::StreamExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::{Provider, ProviderProtocol, ToolCall};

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

    #[test]
    fn lowers_messages_system_updates_tools_and_tool_results() {
        let config = test_config("compatible", "claude-sonnet-4-5");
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
            effort: None,
            max_tokens: DEFAULT_MAX_TOKENS,
            native: None,
            cache: CacheSetting::None,
        })
        .unwrap();
        assert_eq!(
            body,
            json!({
                "model": "claude-sonnet-4-5",
                "system": [{"type": "text", "text": "Base system."}],
                "messages": [
                    {"role": "user", "content": [{"type": "text", "text": "Hello"}]},
                    {"role": "assistant", "content": [
                        {"type": "text", "text": "Checking"},
                        {"type": "tool_use", "id": "call_1", "name": "read", "input": {"file_path": "a.txt"}},
                    ]},
                    {"role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "call_1", "content": "file contents"},
                        {"type": "text", "text": "<system-update>\nLate update &amp; &lt;tag&gt;\n</system-update>"},
                    ]},
                    {"role": "user", "content": [{"type": "text", "text": "Next"}]},
                ],
                "tools": [{
                    "name": "read",
                    "description": "Read a file",
                    "input_schema": {
                        "type": "object",
                        "properties": {"file_path": {"type": "string"}},
                        "required": ["file_path"],
                    },
                }],
                "stream": true,
                "max_tokens": 32_000,
                "temperature": 0.2,
            })
        );
    }

    #[test]
    fn lowers_images_to_anthropic_media_blocks() {
        let config = test_config("compatible", "claude-sonnet-4-5");
        let messages = vec![ChatMessage::user_with_images(
            "look",
            vec![
                ImagePart {
                    url: "data:image/png;base64,AAAA".to_string(),
                    note: "screen".to_string(),
                    mime_type: None,
                    native: None,
                },
                ImagePart {
                    url: "https://example.test/x.png".to_string(),
                    note: String::new(),
                    mime_type: Some("image/png".to_string()),
                    native: None,
                },
            ],
        )];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_tokens: DEFAULT_MAX_TOKENS,
            native: None,
            cache: CacheSetting::None,
        })
        .unwrap();
        assert_eq!(
            body["messages"],
            json!([{
                "role": "user",
                "content": [
                    {"type": "text", "text": "look\n- screen"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}},
                    {"type": "image", "source": {"type": "url", "url": "https://example.test/x.png"}},
                ],
            }])
        );
        assert!(body.get("system").is_none());
        assert!(body.get("tools").is_none());
    }

    #[test]
    fn effort_maps_to_output_config_and_native_provider_headers() {
        let config = test_config("anthropic", "claude-opus-5-1");
        let messages = vec![ChatMessage::system("Base."), ChatMessage::user("Hello")];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.2,
            effort: Some("high"),
            max_tokens: DEFAULT_MAX_TOKENS,
            native: None,
            cache: CacheSetting::None,
        })
        .unwrap();
        assert_eq!(
            body["thinking"],
            json!({
                "type": "adaptive",
                "display": "summarized",
                "block_binding": {"prefix_mismatch_behavior": "drop_block"},
            })
        );
        assert_eq!(body["output_config"], json!({"effort": "high"}));
        let native = headers(&config, &body, true, None);
        assert_eq!(
            native
                .iter()
                .find(|(name, _)| *name == "anthropic-beta")
                .map(|(_, value)| value.as_str()),
            Some("interleaved-thinking-2025-05-14,thinking-binding-controls-2026-08-01")
        );
        assert!(
            native
                .iter()
                .any(|(name, value)| *name == "x-api-key" && value == "test-key")
        );
        assert!(
            native
                .iter()
                .any(|(name, value)| { *name == "anthropic-version" && value == "2023-06-01" })
        );
        assert!(native.iter().all(|(name, _)| *name != "authorization"));
        let compatible = headers(&config, &body, false, None);
        assert!(compatible.iter().all(|(name, _)| *name != "anthropic-beta"));
        assert_eq!(
            endpoint(&config, true),
            "https://example.test/v1/messages?beta=true"
        );
        assert_eq!(endpoint(&config, false), "https://example.test/v1/messages");
        let custom = test_config("custom", "claude-opus-5");
        assert_eq!(endpoint(&custom, true), "https://example.test/v1/messages");
    }

    #[test]
    fn native_system_updates_hold_until_after_the_user_turn() {
        let config = test_config("anthropic", "claude-opus-5");
        let messages = vec![
            ChatMessage::system("Base."),
            ChatMessage::user("Hello"),
            ChatMessage::system("Update"),
            ChatMessage::assistant("Reply"),
        ];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.2,
            effort: None,
            max_tokens: DEFAULT_MAX_TOKENS,
            native: None,
            cache: CacheSetting::None,
        })
        .unwrap();
        assert_eq!(
            body["messages"],
            json!([
                {"role": "user", "content": [{"type": "text", "text": "Hello"}]},
                {"role": "system", "content": [{"type": "text", "text": "Update"}]},
                {"role": "assistant", "content": [{"type": "text", "text": "Reply"}]},
            ])
        );
        assert!(body.get("thinking").is_none());
        let headers = headers(&config, &body, true, None);
        assert_eq!(
            headers
                .iter()
                .find(|(name, _)| *name == "anthropic-beta")
                .map(|(_, value)| value.as_str()),
            Some("interleaved-thinking-2025-05-14")
        );
    }

    #[test]
    fn stream_parser_reports_error_frames_and_invalid_events() {
        let mut parser = AnthropicStreamParser::default();
        let error = parser
            .parse_event(
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"},"retry_after_ms":1000}"#,
            )
            .unwrap_err();
        match error {
            ProviderError::Stream {
                message,
                retry_after,
            } => {
                assert_eq!(message, "overloaded_error: Overloaded");
                assert!(retry_after.is_some());
            }
            other => panic!("unexpected error: {other:?}"),
        }
        let invalid = parser
            .parse_event(r#"{"type":"content_block_delta","delta":"bad"}"#)
            .unwrap_err();
        assert!(
            matches!(
                invalid,
                ProviderError::InvalidOutput { ref message, status: Some(200) }
                    if message == "Invalid anthropic/messages stream event"
            ),
            "{invalid}"
        );
        assert!(!invalid.is_retryable());
        assert!(accepts_sse_frame("message_start", "{}"));
        assert!(!accepts_sse_frame("message_start", ""));
        assert!(!accepts_sse_frame("message_start", "null"));
        assert!(!accepts_sse_frame("message", "[DONE]"));
        assert!(!accepts_sse_frame("other", "{}"));
    }

    #[tokio::test]
    async fn anthropic_http_request_and_stream_events_match_upstream() {
        let sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-opus-5\",\"stop_reason\":null,\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":5,\"cache_creation_input_tokens\":2,\"output_tokens\":1}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"thinking\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"file_path\\\":\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"a.txt\\\"}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":7}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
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
                let mut method = String::new();
                let mut path = String::new();
                let mut parts = request_line.split_whitespace();
                if let Some(value) = parts.next() {
                    method = value.to_string();
                }
                if let Some(value) = parts.next() {
                    path = value.to_string();
                }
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
            mode: "anthropic".to_string(),
            base_url: format!("http://{address}/v1"),
            api_key: "test-key".to_string(),
            model: "claude-opus-5".to_string(),
        })
        .unwrap()
        .with_protocol(ProviderProtocol::AnthropicMessages);
        let tools = vec![read_tool()];
        let session = ProviderSession {
            session_id: "session-1",
            affinity: "affinity-1",
            reasoning_effort: Some("high"),
            max_tokens: None,
            text_verbosity: None,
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
        assert_eq!(path, "/v1/messages?beta=true");
        let header = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(header("x-api-key"), Some("test-key"));
        assert_eq!(header("anthropic-version"), Some("2023-06-01"));
        assert_eq!(
            header("anthropic-beta"),
            Some("interleaved-thinking-2025-05-14")
        );
        assert_eq!(header("authorization"), None);
        assert_eq!(body["model"], json!("claude-opus-5"));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["max_tokens"], json!(32_000));
        assert_eq!(body["temperature"], json!(0.2));
        assert_eq!(
            body["thinking"],
            json!({"type": "adaptive", "display": "summarized"})
        );
        assert_eq!(body["output_config"], json!({"effort": "high"}));
        assert_eq!(body["tools"][0]["name"], json!("read"));
        assert_eq!(
            body["tools"][0]["input_schema"]["required"],
            json!(["path"])
        );

        assert!(matches!(
            &events[0],
            ProviderEvent::ReasoningStart { native: None }
        ));
        assert!(matches!(&events[1], ProviderEvent::Reasoning(text) if text == "thinking"));
        assert!(matches!(
            &events[2],
            ProviderEvent::ReasoningEnd { native: Some(native), text: None }
                if native == &json!({"signature": "sig"})
        ));
        assert!(matches!(&events[3], ProviderEvent::Text(text) if text == "Hi"));
        assert!(matches!(
            &events[4],
            ProviderEvent::ToolCall {
                index: 2,
                id: Some(id),
                name: Some(name),
                arguments: None,
                provider_executed: false,
            } if id == "toolu_1" && name == "read"
        ));
        assert!(matches!(
            &events[5],
            ProviderEvent::ToolCall { index: 2, id: None, name: None, arguments: Some(text) , provider_executed: false}
                if text == "{\"file_path\":"
        ));
        assert!(matches!(
            &events[6],
            ProviderEvent::ToolCall { index: 2, id: None, name: None, arguments: Some(text) , provider_executed: false}
                if text == "\"a.txt\"}"
        ));
        assert!(matches!(
            &events[7],
            ProviderEvent::ToolCallFinal { index: 2, id: Some(id), name: Some(name), arguments, header: None , provider_executed: false}
                if id == "toolu_1" && name == "read" && arguments == "{\"file_path\":\"a.txt\"}"
        ));
        assert!(matches!(
            &events[8],
            ProviderEvent::Usage(usage)
                if usage.input_tokens == 17
                    && usage.cached_tokens == 5
                    && usage.output_tokens == 7
                    && usage.total_tokens == 24
        ));
        assert!(matches!(
            &events[9],
            ProviderEvent::Done { finish_reason: Some(reason) } if reason == "tool_use"
        ));
        assert_eq!(events.len(), 10);
    }
    #[test]
    fn replays_signed_and_redacted_thinking_blocks() {
        let config = test_config("anthropic", "claude-opus-5");
        let messages = vec![
            ChatMessage::user("hi"),
            ChatMessage::assistant("answer").with_reasoning(vec![
                crate::ReasoningPart::new("plan")
                    .with_native(json!({"signature": "sig_1"}))
                    .with_scope("anthropic", "claude-opus-5", "anthropic"),
                crate::ReasoningPart::new("")
                    .with_native(json!({"redactedData": "opaque_1"}))
                    .with_scope("anthropic", "claude-opus-5", "anthropic"),
                crate::ReasoningPart::new("unsigned"),
            ]),
        ];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_tokens: DEFAULT_MAX_TOKENS,
            native: None,
            cache: CacheSetting::None,
        })
        .unwrap();
        assert_eq!(
            body["messages"][1]["content"],
            json!([
                {"type": "thinking", "thinking": "plan", "signature": "sig_1"},
                {"type": "redacted_thinking", "data": "opaque_1"},
                {"type": "text", "text": "answer"},
            ])
        );
    }

    #[test]
    fn replayed_thinking_is_scoped_and_empty_signatures_match_upstream() {
        let config = test_config("anthropic", "claude-opus-5");
        let messages = vec![ChatMessage::assistant("answer").with_reasoning(vec![
            crate::ReasoningPart::new("wrong route")
                .with_native(json!({"signature": "sig_1"}))
                .with_scope("openai", "gpt-5", "anthropic"),
            crate::ReasoningPart::new("streamed empty")
                .with_native(json!({"signature": ""}))
                .with_scope("anthropic", "claude-opus-5", "anthropic"),
        ])];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_tokens: DEFAULT_MAX_TOKENS,
            native: None,
            cache: CacheSetting::None,
        })
        .unwrap();
        assert_eq!(
            body["messages"][0]["content"],
            json!([
                {"type": "thinking", "thinking": "streamed empty", "signature": ""},
                {"type": "text", "text": "answer"},
            ])
        );

        let compatible = test_config("moonshotai", "kimi-k2.6");
        let messages = vec![
            ChatMessage::assistant("answer")
                .with_reasoning(vec![crate::ReasoningPart::new("unsigned")]),
        ];
        let body = build_body(&RequestBody {
            config: &compatible,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_tokens: DEFAULT_MAX_TOKENS,
            native: None,
            cache: CacheSetting::None,
        })
        .unwrap();
        assert_eq!(
            body["messages"][0]["content"],
            json!([
                {"type": "thinking", "thinking": "unsigned", "signature": ""},
                {"type": "text", "text": "answer"},
            ])
        );

        let messages = vec![
            ChatMessage::assistant("answer")
                .with_reasoning(vec![crate::ReasoningPart::new("unsigned")]),
        ];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_tokens: DEFAULT_MAX_TOKENS,
            native: None,
            cache: CacheSetting::None,
        })
        .unwrap();
        assert_eq!(
            body["messages"][0]["content"],
            json!([{"type": "text", "text": "answer"}])
        );
    }

    #[test]
    fn stream_parser_emits_reasoning_metadata_for_signatures_and_redacted_blocks() {
        let mut parser = AnthropicStreamParser::default();
        let mut events = Vec::new();
        for frame in [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_1"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":""}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"opaque_1"}}"#,
            r#"{"type":"content_block_stop","index":1}"#,
        ] {
            events.extend(parser.parse_event(frame).unwrap());
        }
        assert_eq!(
            events,
            vec![
                ProviderEvent::ReasoningStart {
                    native: Some(json!({"signature": ""}))
                },
                ProviderEvent::Reasoning("plan".to_string()),
                ProviderEvent::ReasoningEnd {
                    native: Some(json!({"signature": "sig_1"})),
                    text: None,
                },
                ProviderEvent::ReasoningStart {
                    native: Some(json!({"redactedData": "opaque_1"}))
                },
                ProviderEvent::ReasoningEnd {
                    native: None,
                    text: None,
                },
            ]
        );
        assert!(matches!(
            &events[1],
            ProviderEvent::Reasoning(text) if text == "plan"
        ));
        assert!(matches!(
            &events[2],
            ProviderEvent::ReasoningEnd { native: Some(native), .. }
                if native == &json!({"signature": "sig_1"})
        ));
    }

    #[test]
    fn adaptive_thinking_gates_follow_claude_versions() {
        for (model, expected_thinking, expected_output) in [
            ("claude-sonnet-4-6", true, true),
            ("claude-opus-4-8", true, true),
            ("claude-opus-5", true, true),
            ("claude-sonnet-4-5", true, false),
            ("claude-3-7-sonnet", true, false),
            ("kimi-k2.6", false, false),
        ] {
            let config = test_config("anthropic", model);
            let body = build_body(&RequestBody {
                config: &config,
                messages: &[ChatMessage::user("hi")],
                tools: &[],
                temperature: 0.0,
                effort: Some("low"),
                max_tokens: DEFAULT_MAX_TOKENS,
                native: None,
                cache: CacheSetting::None,
            })
            .unwrap();
            assert_eq!(
                body.get("thinking").is_some(),
                expected_thinking,
                "{model}: {body}"
            );
            assert_eq!(
                body.get("output_config").is_some(),
                expected_output,
                "{model}: {body}"
            );
        }
    }

    fn build_with_native(
        config: &ProviderConfig,
        native: &Value,
        max_tokens: u64,
    ) -> Result<Value, ProviderError> {
        build_body(&RequestBody {
            config,
            messages: &[ChatMessage::user("hi")],
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_tokens,
            native: Some(native),
            cache: CacheSetting::None,
        })
    }

    #[test]
    fn native_thinking_settings_match_upstream_lowering() {
        let config = test_config("anthropic", "claude-sonnet-4-5");
        let enabled = build_with_native(
            &config,
            &json!({"thinking": {"type": "enabled", "budgetTokens": 1024}}),
            4096,
        )
        .unwrap();
        assert_eq!(
            enabled["thinking"],
            json!({"type": "enabled", "budget_tokens": 1024})
        );
        let legacy = build_with_native(
            &config,
            &json!({"thinking": {"type": "enabled", "budget_tokens": 2048}}),
            4096,
        )
        .unwrap();
        assert_eq!(
            legacy["thinking"],
            json!({"type": "enabled", "budget_tokens": 2048})
        );
        let disabled =
            build_with_native(&config, &json!({"thinking": {"type": "disabled"}}), 4096).unwrap();
        assert_eq!(disabled["thinking"], json!({"type": "disabled"}));

        let budget = |max_tokens: u64| {
            build_with_native(
                &config,
                &json!({"thinking": {"type": "enabled", "budgetTokens": 31_999}}),
                max_tokens,
            )
            .unwrap()["thinking"]["budget_tokens"]
                .clone()
        };
        assert_eq!(budget(64_000), json!(31_999));
        assert_eq!(budget(20_000), json!(10_000));
        assert_eq!(budget(1_500), json!(1_024));

        let error = build_with_native(&config, &json!({"thinking": {"type": "enabled"}}), 4096)
            .unwrap_err();
        assert!(error.to_string().contains("budgetTokens"), "{error}");

        for malformed in [
            json!({"service_tier": 1}),
            json!({"metadata": {"user_id": 42}}),
            json!({"cache_control": {"type": "ephemeral", "ttl": "future-ttl"}}),
            json!({"output_config": {"format": {"type": "text"}}}),
            json!({"thinking": {"type": "automatic"}}),
        ] {
            assert!(
                build_with_native(&config, &malformed, 4096).is_err(),
                "expected malformed options to fail: {malformed}"
            );
        }
    }

    #[test]
    fn native_anthropic_options_lower_and_pass_through_like_upstream() {
        let config = test_config("anthropic", "claude-sonnet-4-6");
        let adaptive = build_with_native(
            &config,
            &json!({
                "thinking": {"type": "adaptive", "display": "summarized"},
                "effort": "low"
            }),
            DEFAULT_MAX_TOKENS,
        )
        .unwrap();
        assert_eq!(
            adaptive["thinking"],
            json!({"type": "adaptive", "display": "summarized"})
        );
        assert_eq!(adaptive["output_config"], json!({"effort": "low"}));

        let future = build_with_native(
            &config,
            &json!({
                "thinking": {"type": "adaptive", "display": "future-display"},
                "service_tier": "future-tier"
            }),
            DEFAULT_MAX_TOKENS,
        )
        .unwrap();
        assert_eq!(future["thinking"]["display"], json!("future-display"));
        assert_eq!(future["service_tier"], json!("future-tier"));

        let snake = build_with_native(
            &config,
            &json!({
                "service_tier": "auto",
                "metadata": {"user_id": "user_1"},
                "container": {"id": "container_1"},
                "inference_geo": "us",
                "cache_control": {"type": "ephemeral", "ttl": "1h"},
                "output_config": {
                    "format": {"type": "json_schema", "schema": {"type": "object"}}
                },
                "custom_option": {"nested": true}
            }),
            DEFAULT_MAX_TOKENS,
        )
        .unwrap();
        assert_eq!(snake["service_tier"], json!("auto"));
        assert_eq!(snake["metadata"], json!({"user_id": "user_1"}));
        assert_eq!(snake["container"], json!({"id": "container_1"}));
        assert_eq!(snake["inference_geo"], json!("us"));
        assert_eq!(
            snake["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
        assert_eq!(
            snake["output_config"],
            json!({"format": {"type": "json_schema", "schema": {"type": "object"}}})
        );
        assert_eq!(snake["custom_option"], json!({"nested": true}));

        let camel = build_with_native(
            &config,
            &json!({
                "serviceTier": "standard_only",
                "container": "container_2",
                "inferenceGeo": "eu",
                "cacheControl": {"type": "ephemeral"},
                "outputConfig": {"effort": "low"}
            }),
            DEFAULT_MAX_TOKENS,
        )
        .unwrap();
        assert_eq!(camel["service_tier"], json!("standard_only"));
        assert_eq!(camel["container"], json!("container_2"));
        assert_eq!(camel["inference_geo"], json!("eu"));
        assert_eq!(camel["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(camel["output_config"], json!({"effort": "low"}));

        let managed = build_with_native(
            &config,
            &json!({
                "contextManagement": {
                    "edits": [{
                        "type": "compact_20260112",
                        "trigger": {"type": "input_tokens", "value": 50000},
                        "pauseAfterCompaction": true,
                        "instructions": "keep decisions"
                    }]
                }
            }),
            DEFAULT_MAX_TOKENS,
        )
        .unwrap();
        assert_eq!(
            managed["context_management"],
            json!({
                "edits": [{
                    "type": "compact_20260112",
                    "trigger": {"type": "input_tokens", "value": 50000},
                    "pause_after_compaction": true,
                    "instructions": "keep decisions"
                }]
            })
        );
        let headers = headers(&config, &managed, true, None);
        assert!(
            headers
                .iter()
                .any(|(name, value)| *name == "anthropic-beta"
                    && value.contains("compact-2026-01-12")),
            "{headers:?}"
        );
    }

    #[test]
    fn thinking_block_binding_defaults_follow_claude_versions() {
        let config = test_config("anthropic", "claude-opus-5-1");
        let body = build_with_native(&config, &json!({}), DEFAULT_MAX_TOKENS).unwrap();
        assert_eq!(
            body["thinking"],
            json!({
                "type": "adaptive",
                "block_binding": {"prefix_mismatch_behavior": "drop_block"}
            })
        );
        let beta = headers(&config, &body, true, None)
            .into_iter()
            .find(|(name, _)| *name == "anthropic-beta")
            .map(|(_, value)| value);
        assert_eq!(
            beta.as_deref(),
            Some("interleaved-thinking-2025-05-14,thinking-binding-controls-2026-08-01")
        );

        let disabled = build_with_native(
            &config,
            &json!({"thinking": {"type": "disabled"}}),
            DEFAULT_MAX_TOKENS,
        )
        .unwrap();
        assert_eq!(disabled["thinking"], json!({"type": "disabled"}));
        assert_eq!(
            headers(&config, &disabled, true, None)
                .into_iter()
                .find(|(name, _)| *name == "anthropic-beta")
                .map(|(_, value)| value)
                .as_deref(),
            Some("interleaved-thinking-2025-05-14")
        );

        let custom = build_with_native(
            &config,
            &json!({"thinking": {
                "type": "adaptive",
                "block_binding": {"prefix_mismatch_behavior": "error"}
            }}),
            DEFAULT_MAX_TOKENS,
        )
        .unwrap();
        assert_eq!(
            custom["thinking"]["block_binding"],
            json!({"prefix_mismatch_behavior": "error"})
        );

        let budgeted = build_with_native(
            &config,
            &json!({"thinking": {"type": "enabled", "budgetTokens": 2048}}),
            DEFAULT_MAX_TOKENS,
        )
        .unwrap();
        assert_eq!(
            budgeted["thinking"],
            json!({
                "type": "enabled",
                "budget_tokens": 2048,
                "block_binding": {"prefix_mismatch_behavior": "drop_block"}
            })
        );
    }

    #[test]
    fn manual_claude_models_use_budgeted_thinking() {
        for (model, expect_effort) in [
            ("claude-sonnet-4-5", false),
            ("claude-3-7-sonnet", false),
            ("claude-sonnet-3-7", false),
            ("claude-opus-4-5", true),
        ] {
            let config = test_config("anthropic", model);
            let body = build_body(&RequestBody {
                config: &config,
                messages: &[ChatMessage::user("hi")],
                tools: &[],
                temperature: 0.0,
                effort: Some("high"),
                max_tokens: DEFAULT_MAX_TOKENS,
                native: None,
                cache: CacheSetting::None,
            })
            .unwrap();
            assert_eq!(
                body["thinking"],
                json!({"type": "enabled", "budget_tokens": 16_000}),
                "{model}: {body}"
            );
            assert_eq!(
                body.get("output_config").is_some(),
                expect_effort,
                "{model}: {body}"
            );
            if expect_effort {
                assert_eq!(body["output_config"], json!({"effort": "high"}));
            }
        }
    }

    fn build_with_cache(
        config: &ProviderConfig,
        messages: &[ChatMessage],
        tools: &[Value],
        cache: CacheSetting,
    ) -> Result<Value, ProviderError> {
        build_body(&RequestBody {
            config,
            messages,
            tools,
            temperature: 0.0,
            effort: None,
            max_tokens: DEFAULT_MAX_TOKENS,
            native: None,
            cache,
        })
    }

    #[test]
    fn auto_cache_policy_marks_last_tool_system_and_conversation_tail() {
        let config = test_config("anthropic", "claude-sonnet-4-6");
        let messages = vec![
            ChatMessage::system("Base agent"),
            ChatMessage::user("first user"),
            ChatMessage::assistant("assistant reply"),
            ChatMessage::user("latest user"),
        ];
        let tools = vec![read_tool()];
        let body = build_with_cache(&config, &messages, &tools, CacheSetting::Auto).unwrap();
        assert_eq!(
            body["tools"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(
            body["system"],
            json!([{
                "type": "text",
                "text": "Base agent",
                "cache_control": {"type": "ephemeral"},
            }])
        );
        assert_eq!(
            body["messages"][0],
            json!({"role": "user", "content": [{"type": "text", "text": "first user"}]})
        );
        assert_eq!(
            body["messages"][1],
            json!({"role": "assistant", "content": [{"type": "text", "text": "assistant reply"}]})
        );
        assert_eq!(
            body["messages"][2],
            json!({
                "role": "user",
                "content": [{
                    "type": "text",
                    "text": "latest user",
                    "cache_control": {"type": "ephemeral"},
                }],
            })
        );
    }

    #[test]
    fn cache_policy_none_and_granular_object_options() {
        let config = test_config("anthropic", "claude-sonnet-4-6");
        let messages = vec![
            ChatMessage::system("Base agent"),
            ChatMessage::user("Hello"),
        ];
        let tools = vec![read_tool()];
        let none = build_with_cache(&config, &messages, &tools, CacheSetting::None).unwrap();
        assert!(!none.to_string().contains("cache_control"), "{none}");

        let tools_only = build_with_cache(
            &config,
            &messages,
            &tools,
            CacheSetting::Object {
                tools: Some(true),
                system: Some(false),
                messages: Some(crate::cache::MessagesCacheSetting::Disabled),
                ttl: None,
            },
        )
        .unwrap();
        assert_eq!(
            tools_only["tools"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert!(tools_only["system"][0].get("cache_control").is_none());
        assert!(
            tools_only["messages"][0]["content"][0]
                .get("cache_control")
                .is_none()
        );

        let latest_assistant = build_with_cache(
            &config,
            &[
                ChatMessage::user("u1"),
                ChatMessage::assistant("a1"),
                ChatMessage::user("u2"),
            ],
            &[],
            CacheSetting::Object {
                tools: Some(false),
                system: Some(false),
                messages: Some(crate::cache::MessagesCacheSetting::LatestAssistant),
                ttl: None,
            },
        )
        .unwrap();
        assert!(
            latest_assistant["messages"][0]["content"][0]
                .get("cache_control")
                .is_none()
        );
        assert_eq!(
            latest_assistant["messages"][1]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert!(
            latest_assistant["messages"][2]["content"][0]
                .get("cache_control")
                .is_none()
        );

        let tail_two = build_with_cache(
            &config,
            &[
                ChatMessage::user("u1"),
                ChatMessage::assistant("a1"),
                ChatMessage::user("u2"),
                ChatMessage::assistant("a2"),
            ],
            &[],
            CacheSetting::Object {
                tools: Some(false),
                system: Some(false),
                messages: Some(crate::cache::MessagesCacheSetting::Tail(2)),
                ttl: None,
            },
        )
        .unwrap();
        assert!(
            tail_two["messages"][0]["content"][0]
                .get("cache_control")
                .is_none()
        );
        assert!(
            tail_two["messages"][1]["content"][0]
                .get("cache_control")
                .is_none()
        );
        assert_eq!(
            tail_two["messages"][2]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(
            tail_two["messages"][3]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn cache_ttl_flows_through_markers_and_invalid_ttl_is_rejected() {
        let config = test_config("anthropic", "claude-sonnet-4-6");
        let messages = vec![ChatMessage::system("Sys"), ChatMessage::user("hi")];
        let tools = vec![read_tool()];
        let body = build_with_cache(
            &config,
            &messages,
            &tools,
            CacheSetting::from_ttl(Some("1h")),
        )
        .unwrap();
        assert_eq!(
            body["tools"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );

        let error = build_with_cache(
            &config,
            &messages,
            &tools,
            CacheSetting::Object {
                tools: None,
                system: None,
                messages: None,
                ttl: Some("future-ttl".to_string()),
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("cache.ttl"), "{error}");
    }

    #[test]
    fn cache_message_targets_cover_media_tool_results_and_assistant_tool_calls() {
        let config = test_config("anthropic", "claude-sonnet-4-6");
        let image_only = vec![ChatMessage::user_with_images(
            "",
            vec![ImagePart {
                url: "data:image/png;base64,AAECAw==".to_string(),
                note: String::new(),
                mime_type: None,
                native: None,
            }],
        )];
        let body = build_with_cache(
            &config,
            &image_only,
            &[],
            CacheSetting::Object {
                tools: Some(false),
                system: Some(false),
                messages: Some(crate::cache::MessagesCacheSetting::Tail(1)),
                ttl: None,
            },
        )
        .unwrap();
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );

        let tool_turn = vec![
            ChatMessage::user("Question"),
            ChatMessage::assistant_tool_calls(
                None,
                vec![ToolCall::function("call_1", "lookup", "{}")],
            ),
            ChatMessage::tool("call_1", "Result"),
        ];
        let assistant_mark = build_with_cache(
            &config,
            &tool_turn,
            &[],
            CacheSetting::Object {
                tools: Some(false),
                system: Some(false),
                messages: Some(crate::cache::MessagesCacheSetting::LatestAssistant),
                ttl: None,
            },
        )
        .unwrap();
        assert_eq!(
            assistant_mark["messages"][1]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert!(
            assistant_mark["messages"][2]["content"][0]
                .get("cache_control")
                .is_none()
        );

        let tool_result_mark =
            build_with_cache(&config, &tool_turn, &[], CacheSetting::Auto).unwrap();
        assert_eq!(
            tool_result_mark["messages"][2]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert!(
            tool_result_mark["messages"][1]["content"][0]
                .get("cache_control")
                .is_none()
        );

        let reasoning_only = vec![
            ChatMessage::assistant("").with_reasoning(vec![crate::ReasoningPart::new("plan")]),
        ];
        let reasoning = build_with_cache(
            &config,
            &reasoning_only,
            &[],
            CacheSetting::Object {
                tools: Some(false),
                system: Some(false),
                messages: Some(crate::cache::MessagesCacheSetting::LatestAssistant),
                ttl: None,
            },
        )
        .unwrap();
        assert!(
            !reasoning.to_string().contains("cache_control"),
            "{reasoning}"
        );
    }

    #[test]
    fn cache_policy_budget_caps_auto_placements_on_the_wire() {
        let config = test_config("anthropic", "claude-sonnet-4-6");
        let messages = vec![
            ChatMessage::system("System"),
            ChatMessage::user("u1"),
            ChatMessage::assistant("a1"),
            ChatMessage::user("u2"),
            ChatMessage::assistant("a2"),
        ];
        let tools = vec![read_tool()];
        let body = build_with_cache(
            &config,
            &messages,
            &tools,
            CacheSetting::Object {
                tools: None,
                system: None,
                messages: Some(crate::cache::MessagesCacheSetting::Tail(4)),
                ttl: None,
            },
        )
        .unwrap();
        assert_eq!(
            body["tools"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        // Policy budget is 4: tool + system + the two oldest messages in the
        // tail window. Later messages receive no hint.
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(
            body["messages"][1]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert!(
            body["messages"][2]["content"][0]
                .get("cache_control")
                .is_none()
        );
        assert!(
            body["messages"][3]["content"][0]
                .get("cache_control")
                .is_none()
        );
    }

    #[test]
    fn cache_tail_marks_wrapped_and_native_system_updates() {
        let wrapped_config = test_config("anthropic", "claude-sonnet-4-5");
        let wrapped = build_with_cache(
            &wrapped_config,
            &[
                ChatMessage::user("Before."),
                ChatMessage::system("Operator update."),
            ],
            &[],
            CacheSetting::Auto,
        )
        .unwrap();
        assert_eq!(
            wrapped["messages"][0],
            json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "Before."},
                    {
                        "type": "text",
                        "text": "<system-update>\nOperator update.\n</system-update>",
                        "cache_control": {"type": "ephemeral"},
                    },
                ],
            })
        );

        let native_config = test_config("anthropic", "claude-opus-4-8");
        let native = build_with_cache(
            &native_config,
            &[
                ChatMessage::user("Before."),
                ChatMessage::system("Operator update."),
            ],
            &[],
            CacheSetting::Auto,
        )
        .unwrap();
        assert_eq!(
            native["messages"][1],
            json!({
                "role": "system",
                "content": [{
                    "type": "text",
                    "text": "Operator update.",
                    "cache_control": {"type": "ephemeral"},
                }],
            })
        );
    }

    fn parse_stream_events(data: &[&str]) -> Result<Vec<ProviderEvent>, ProviderError> {
        let mut parser = AnthropicStreamParser::new("anthropic");
        let mut events = Vec::new();
        for line in data {
            events.extend(parser.parse_event(line)?);
        }
        Ok(events)
    }

    #[test]
    fn stream_decodes_server_tool_use_and_typed_result() {
        let events = parse_stream_events(&[
            r#"{"type":"message_start","message":{"usage":{"input_tokens":5}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"srvtoolu_abc","name":"web_search"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"effect 4\"}"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"web_search_tool_result","tool_use_id":"srvtoolu_abc","content":[{"type":"web_search_result","url":"https://example.com","title":"Example"}]}}"#,
            r#"{"type":"content_block_stop","index":1}"#,
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"Found it."}}"#,
            r#"{"type":"content_block_stop","index":2}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":8}}"#,
            r#"{"type":"message_stop"}"#,
        ])
        .unwrap();
        assert!(matches!(
            &events[0],
            ProviderEvent::ToolCall { index: 0, id: Some(id), name: Some(name), arguments: None, provider_executed: true }
                if id == "srvtoolu_abc" && name == "web_search"
        ));
        assert!(matches!(
            &events[1],
            ProviderEvent::ToolCall { index: 0, id: None, name: None, arguments: Some(fragment), provider_executed: true }
                if fragment == r#"{"query":"effect 4"}"#
        ));
        assert!(matches!(
            &events[2],
            ProviderEvent::ToolCallFinal { index: 0, id: Some(id), name: Some(name), arguments, header: None, provider_executed: true }
                if id == "srvtoolu_abc" && name == "web_search" && arguments == r#"{"query":"effect 4"}"#
        ));
        let expected_content = json!([{
            "type": "web_search_result",
            "url": "https://example.com",
            "title": "Example",
        }]);
        assert!(matches!(
            &events[3],
            ProviderEvent::ToolResult { id, name, content, is_error: false, result_type: None, native: Some(native) }
                if id == "srvtoolu_abc"
                    && name == "web_search"
                    && content.as_ref() == &expected_content
                    && native.as_ref() == &json!({"blockType": "web_search_tool_result", "result": expected_content})
        ));
        assert!(matches!(&events[4], ProviderEvent::Text(text) if text == "Found it."));
        assert!(
            matches!(&events[5], ProviderEvent::Usage(usage) if usage.input_tokens == 5 && usage.output_tokens == 8)
        );
        assert!(
            matches!(&events[6], ProviderEvent::Done { finish_reason: Some(reason) } if reason == "end_turn")
        );
    }

    #[test]
    fn stream_marks_server_tool_result_errors() {
        let events = parse_stream_events(&[
            r#"{"type":"message_start","message":{"usage":{"input_tokens":5}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"srvtoolu_x","name":"web_search"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"q\"}"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"web_search_tool_result","tool_use_id":"srvtoolu_x","content":{"type":"web_search_tool_result_error","error_code":"max_uses_exceeded"}}}"#,
            r#"{"type":"content_block_stop","index":1}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
            r#"{"type":"message_stop"}"#,
        ])
        .unwrap();
        assert!(matches!(
            events.iter().find(|event| matches!(event, ProviderEvent::ToolResult { .. })),
            Some(ProviderEvent::ToolResult { id, name, is_error: true, content, .. })
                if id == "srvtoolu_x"
                    && name == "web_search"
                    && content["type"] == "web_search_tool_result_error"
        ));
    }

    #[test]
    fn stream_rejects_malformed_server_tool_input() {
        let error = parse_stream_events(&[
            r#"{"type":"message_start","message":{"usage":{"input_tokens":5}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"call_1","name":"web_search"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"partial"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
        ])
        .unwrap_err();
        assert!(
            matches!(
                &error,
                ProviderError::InvalidOutput { message, status: Some(200) }
                    if message.contains(
                        "Invalid JSON input for anthropic-messages tool call web_search"
                    )
            ),
            "{error}"
        );
        assert!(!error.is_retryable());
    }

    #[test]
    fn lowers_hosted_server_tools_round_trip() {
        let config = test_config("anthropic", "claude-sonnet-4-6");
        let messages = vec![
            ChatMessage::user("Search for something."),
            ChatMessage::assistant_tool_calls(
                Some("Found it.".to_string()),
                vec![
                    ToolCall::function("srvtoolu.abc", "web_search", r#"{"query":"effect 4"}"#)
                        .with_provider_executed(true)
                        .with_hosted_result(Some(HostedToolResult {
                            content: json!([{"url": "https://example.com"}]),
                            is_error: false,
                            result_type: None,
                            metadata_key: None,
                            native: None,
                        })),
                ],
            ),
            ChatMessage::user("Thanks."),
        ];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_tokens: DEFAULT_MAX_TOKENS,
            native: None,
            cache: CacheSetting::None,
        })
        .unwrap();
        assert_eq!(
            body["messages"][1],
            json!({
                "role": "assistant",
                "content": [
                    {"type": "server_tool_use", "id": "srvtoolu_abc", "name": "web_search", "input": {"query": "effect 4"}},
                    {"type": "web_search_tool_result", "tool_use_id": "srvtoolu_abc", "content": [{"url": "https://example.com"}]},
                    {"type": "text", "text": "Found it."},
                ],
            })
        );
    }

    #[test]
    fn rejects_unknown_server_tool_round_trip_name() {
        let config = test_config("anthropic", "claude-sonnet-4-6");
        let messages = vec![ChatMessage::assistant_tool_calls(
            None,
            vec![
                ToolCall::function("srvtoolu_abc", "future_server_tool", "{}")
                    .with_provider_executed(true)
                    .with_hosted_result(Some(HostedToolResult {
                        content: json!({}),
                        is_error: false,
                        result_type: None,
                        metadata_key: None,
                        native: None,
                    })),
            ],
        )];
        let error = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_tokens: DEFAULT_MAX_TOKENS,
            native: None,
            cache: CacheSetting::None,
        })
        .unwrap_err();
        assert!(error.to_string().contains("future_server_tool"), "{error}");
    }

    #[test]
    fn replays_compaction_blocks_and_requests_compaction_beta() {
        let config = test_config("anthropic", "claude-opus-4-6");
        for summary in [Some("Summary of the conversation".to_string()), None] {
            let messages = vec![
                ChatMessage::user("hello"),
                ChatMessage::assistant("").with_compaction(Some(crate::ChatCompaction {
                    provider: "anthropic".to_string(),
                    id: None,
                    text: summary.clone(),
                    encrypted: None,
                })),
                ChatMessage::user("continue"),
            ];
            let body = build_body(&RequestBody {
                config: &config,
                messages: &messages,
                tools: &[],
                temperature: 0.0,
                effort: None,
                max_tokens: DEFAULT_MAX_TOKENS,
                native: None,
                cache: CacheSetting::None,
            })
            .unwrap();
            assert_eq!(
                body["messages"][1],
                json!({
                    "role": "assistant",
                    "content": [{"type": "compaction", "content": summary}],
                })
            );
            let beta = headers(&config, &body, true, None)
                .into_iter()
                .find(|(name, _)| *name == "anthropic-beta")
                .map(|(_, value)| value)
                .unwrap();
            assert!(
                beta.split(',').any(|item| item == "compact-2026-01-12"),
                "{beta}"
            );
        }
        let wrong = vec![
            ChatMessage::assistant("").with_compaction(Some(crate::ChatCompaction {
                provider: "google".to_string(),
                id: None,
                text: Some("summary".to_string()),
                encrypted: None,
            })),
        ];
        let error = build_body(&RequestBody {
            config: &config,
            messages: &wrong,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_tokens: DEFAULT_MAX_TOKENS,
            native: None,
            cache: CacheSetting::None,
        })
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Compaction state must be replayed to its originating provider and API"),
            "{error}"
        );
    }

    #[test]
    fn stream_decodes_compaction_lifecycle() {
        for summary in [Some("Summary of the conversation"), None] {
            let delta = json!({"type": "content_block_delta", "index": 0, "delta": {"type": "compaction_delta", "content": summary}}).to_string();
            let lines = [
                r#"{"type":"message_start","message":{"usage":{"input_tokens":50000,"output_tokens":0}}}"#.to_string(),
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"compaction","content":null}}"#.to_string(),
                delta,
                r#"{"type":"content_block_stop","index":0}"#.to_string(),
                r#"{"type":"message_delta","delta":{"stop_reason":"compaction"},"usage":{"input_tokens":1000,"output_tokens":5,"iterations":[{"type":"compaction","input_tokens":50000,"output_tokens":1000,"cache_read_input_tokens":10},{"type":"message","input_tokens":1000,"output_tokens":5}]}}"#.to_string(),
                r#"{"type":"message_stop"}"#.to_string(),
            ];
            let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
            let events = parse_stream_events(&refs).unwrap();
            assert!(matches!(
                &events[0],
                ProviderEvent::Compaction { provider, text, .. }
                    if provider == "anthropic" && text.as_deref() == summary
            ));
            assert!(
                matches!(&events[1], ProviderEvent::Usage(usage) if usage.input_tokens == 51010 && usage.output_tokens == 1005 && usage.total_tokens == 52015)
            );
            assert!(
                matches!(&events[2], ProviderEvent::Done { finish_reason: Some(reason) } if reason == "compaction")
            );
        }
    }

    #[test]
    fn stream_rejects_malformed_compaction_lifecycle() {
        let invalid_start = parse_stream_events(&[
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"compaction","content":42}}"#,
        ])
        .unwrap_err();
        assert!(
            matches!(
                &invalid_start,
                ProviderError::InvalidOutput { message, status: Some(200) }
                    if message.contains("Invalid anthropic/messages stream event")
            ),
            "{invalid_start}"
        );
        assert!(!invalid_start.is_retryable());

        let missing_start = parse_stream_events(&[
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"compaction_delta","content":"no start"}}"#,
        ])
        .unwrap_err();
        assert!(
            matches!(
                &missing_start,
                ProviderError::InvalidOutput { message, status: Some(200) }
                    if message.contains("Compaction delta is missing its block or content")
            ),
            "{missing_start}"
        );
        assert!(!missing_start.is_retryable());

        let incomplete = parse_stream_events(&[
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"compaction","content":null}}"#,
            r#"{"type":"message_stop"}"#,
        ])
        .unwrap_err();
        assert!(
            matches!(
                &incomplete,
                ProviderError::InvalidOutput { message, status: Some(200) }
                    if message.contains("Response ended with an incomplete compaction block")
            ),
            "{incomplete}"
        );
        assert!(!incomplete.is_retryable());
    }

    #[test]
    fn lowers_generation_options_and_tool_choice_from_native() {
        let config = test_config("anthropic", "claude-sonnet-4-6");
        let tools = vec![read_tool()];
        let native = json!({
            "topP": 0.8,
            "topK": 40,
            "stop": ["STOP", "END"],
            "toolChoice": {
                "type": "tool",
                "name": "read",
                "disableParallelToolUse": true,
            },
        });
        let body = build_body(&RequestBody {
            config: &config,
            messages: &[ChatMessage::user("hi")],
            tools: &tools,
            temperature: 0.2,
            effort: None,
            max_tokens: DEFAULT_MAX_TOKENS,
            native: Some(&native),
            cache: CacheSetting::None,
        })
        .unwrap();
        assert_eq!(body["top_p"], json!(0.8));
        assert_eq!(body["top_k"], json!(40));
        assert_eq!(body["stop_sequences"], json!(["STOP", "END"]));
        assert_eq!(
            body["tool_choice"],
            json!({"type": "tool", "name": "read", "disable_parallel_tool_use": true})
        );

        for (choice, expected) in [
            (json!("auto"), json!({"type": "auto"})),
            (json!("none"), json!({"type": "none"})),
            (json!("required"), json!({"type": "any"})),
            (
                json!({"type": "auto", "disableParallelToolUse": false}),
                json!({"type": "auto", "disable_parallel_tool_use": false}),
            ),
        ] {
            let body = build_body(&RequestBody {
                config: &config,
                messages: &[ChatMessage::user("hi")],
                tools: &tools,
                temperature: 0.0,
                effort: None,
                max_tokens: DEFAULT_MAX_TOKENS,
                native: Some(&json!({"toolChoice": choice})),
                cache: CacheSetting::None,
            })
            .unwrap();
            assert_eq!(body["tool_choice"], expected, "{choice}");
        }
        let no_tools = build_body(&RequestBody {
            config: &config,
            messages: &[ChatMessage::user("hi")],
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_tokens: DEFAULT_MAX_TOKENS,
            native: Some(&json!({"toolChoice": "required"})),
            cache: CacheSetting::None,
        })
        .unwrap();
        assert!(no_tools.get("tool_choice").is_none());

        for malformed in [
            json!({"topP": "fast"}),
            json!({"topK": "many"}),
            json!({"stop": "END"}),
            json!({"stop": [1]}),
            json!({"toolChoice": {"type": "sometimes"}}),
        ] {
            assert!(
                build_body(&RequestBody {
                    config: &config,
                    messages: &[ChatMessage::user("hi")],
                    tools: &tools,
                    temperature: 0.0,
                    effort: None,
                    max_tokens: DEFAULT_MAX_TOKENS,
                    native: Some(&malformed),
                    cache: CacheSetting::None,
                })
                .is_err(),
                "malformed options must fail: {malformed}"
            );
        }
    }

    #[test]
    fn lowers_media_mime_options_remote_sources_and_video() {
        let config = test_config("anthropic", "claude-sonnet-4-5");
        let scoped = |payload: Value| {
            crate::NativeContent::new(payload, "anthropic", "claude-sonnet-4-5", "anthropic")
        };
        let messages = vec![ChatMessage::user_with_images(
            "files",
            vec![
                ImagePart {
                    url: "https://example.test/report.pdf".to_string(),
                    note: String::new(),
                    mime_type: Some("application/pdf".to_string()),
                    native: Some(scoped(json!({
                        "title": "Custom",
                        "context": "ctx",
                        "citations": {"enabled": true},
                    }))),
                },
                ImagePart {
                    url: "https://example.test/clip.mp4".to_string(),
                    note: String::new(),
                    mime_type: Some("video/mp4".to_string()),
                    native: None,
                },
                ImagePart {
                    url: "data:image/png;base64,AAAA".to_string(),
                    note: String::new(),
                    mime_type: Some("image/jpeg".to_string()),
                    native: Some(scoped(json!({
                        "transformations": {"oversized_image": "error"},
                    }))),
                },
                ImagePart {
                    url: "file-anything".to_string(),
                    note: String::new(),
                    mime_type: Some("image/png".to_string()),
                    native: Some(scoped(json!({"file_id": "file_abc"}))),
                },
                ImagePart {
                    url: "data:application/pdf;base64,JVBERi0xLjQ=".to_string(),
                    note: "report.pdf".to_string(),
                    mime_type: None,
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
                max_tokens: DEFAULT_MAX_TOKENS,
                native: None,
                cache: CacheSetting::None,
            })
        };
        let body = build(&messages).unwrap();
        assert_eq!(
            body["messages"],
            json!([{
                "role": "user",
                "content": [
                    {"type": "text", "text": "files\n- report.pdf"},
                    {
                        "type": "document",
                        "source": {"type": "url", "url": "https://example.test/report.pdf"},
                        "title": "Custom",
                        "context": "ctx",
                        "citations": {"enabled": true},
                    },
                    {"type": "video", "source": {"type": "url", "url": "https://example.test/clip.mp4"}},
                    {
                        "type": "image",
                        "source": {"type": "base64", "media_type": "image/jpeg", "data": "AAAA"},
                        "transformations": {"oversized_image": "error"},
                    },
                    {"type": "image", "source": {"type": "file", "file_id": "file_abc"}},
                    {
                        "type": "document",
                        "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0xLjQ="},
                        "title": "report.pdf",
                    },
                ],
            }])
        );

        let bad_options = vec![ChatMessage::user_with_images(
            "",
            vec![ImagePart {
                url: "data:image/png;base64,AAAA".to_string(),
                note: String::new(),
                mime_type: Some("image/png".to_string()),
                native: Some(scoped(json!({"citations": {"enabled": "yes"}}))),
            }],
        )];
        let error = build(&bad_options).unwrap_err();
        assert!(error.to_string().contains("media options"), "{error}");

        let unsupported = vec![ChatMessage::user_with_images(
            "",
            vec![ImagePart {
                url: "data:text/html;base64,PGh0bWw+".to_string(),
                note: String::new(),
                mime_type: None,
                native: None,
            }],
        )];
        let error = build(&unsupported).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("does not support media type text/html"),
            "{error}"
        );
    }
    #[test]
    fn usage_iterations_context_tokens_and_partial_totals() {
        let stream = |usage: Value| {
            let lines = [
                json!({"type":"message_start","message":{"usage":usage}}).to_string(),
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#.to_string(),
                r#"{"type":"message_stop"}"#.to_string(),
            ];
            let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
            let events = parse_stream_events(&refs).unwrap();
            events
                .into_iter()
                .find_map(|event| match event {
                    ProviderEvent::Usage(usage) => Some(usage),
                    _ => None,
                })
                .expect("usage event")
        };

        let empty = stream(json!({
            "input_tokens": 2, "output_tokens": 3,
            "cache_read_input_tokens": null, "iterations": []
        }));
        assert_eq!(empty.input_tokens, 2);
        assert_eq!(empty.output_tokens, 3);
        assert_eq!(empty.total_tokens, 5);
        assert_eq!(empty.context_tokens, None);

        let compaction = stream(json!({
            "input_tokens": 0, "output_tokens": 0,
            "iterations": [{
                "type": "compaction", "input_tokens": 7,
                "cache_read_input_tokens": 3, "output_tokens": 2
            }]
        }));
        assert_eq!(compaction.input_tokens, 10);
        assert_eq!(compaction.output_tokens, 2);
        assert_eq!(compaction.context_tokens, None);

        let partial = stream(json!({
            "iterations": [
                {"type": "compaction", "input_tokens": 7, "cache_creation_input_tokens": 2},
                {"type": "message", "output_tokens": 3}
            ]
        }));
        assert_eq!(partial.input_tokens, 9);
        assert_eq!(partial.output_tokens, 3);
        assert_eq!(partial.context_tokens, None);

        let fallback = stream(json!({
            "input_tokens": 150, "output_tokens": 220,
            "cache_read_input_tokens": 180000, "cache_creation_input_tokens": 500,
            "iterations": [
                {
                    "type": "message", "input_tokens": 100,
                    "cache_read_input_tokens": 90000,
                    "cache_creation_input_tokens": 500, "output_tokens": 20
                },
                {
                    "type": "fallback_message", "input_tokens": 50,
                    "cache_read_input_tokens": 90000,
                    "cache_creation_input_tokens": 0, "output_tokens": 200
                }
            ]
        }));
        assert_eq!(fallback.input_tokens, 180650);
        assert_eq!(fallback.cached_tokens, 180000);
        assert_eq!(fallback.output_tokens, 220);
        assert_eq!(fallback.total_tokens, 180870);
        assert_eq!(fallback.context_tokens, Some(90050));
    }

    #[test]
    fn streaming_usage_merge_retains_iteration_context_tokens() {
        let lines = [
            r#"{"type":"message_start","message":{"usage":{"input_tokens":100,"cache_read_input_tokens":90000,"cache_creation_input_tokens":500,"output_tokens":0}}}"#.to_string(),
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":150,"output_tokens":220,"cache_read_input_tokens":180000,"cache_creation_input_tokens":500,"iterations":[{"type":"message","input_tokens":100,"cache_read_input_tokens":90000,"cache_creation_input_tokens":500,"output_tokens":20},{"type":"fallback_message","input_tokens":50,"cache_read_input_tokens":90000,"cache_creation_input_tokens":0,"output_tokens":200}]}}"#.to_string(),
            r#"{"type":"message_stop"}"#.to_string(),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let events = parse_stream_events(&refs).unwrap();
        let usage = events
            .into_iter()
            .find_map(|event| match event {
                ProviderEvent::Usage(usage) => Some(usage),
                _ => None,
            })
            .expect("usage event");
        assert_eq!(usage.input_tokens, 180650);
        assert_eq!(usage.cached_tokens, 180000);
        assert_eq!(usage.output_tokens, 220);
        assert_eq!(usage.total_tokens, 180870);
        assert_eq!(usage.context_tokens, Some(90050));
    }
}
