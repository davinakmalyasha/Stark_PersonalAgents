//! Gemini Generate Content protocol: request lowering and SSE stream parser.
//!
//! Ports upstream `vendor/opencode/packages/ai/src/protocols/gemini.ts` for
//! Stark's message/tool surface. Continuation-token request replay, media
//! output, safety settings and native reasoning/signature replay are not yet
//! represented by Stark's `ChatMessage`/`ProviderEvent` contract; unsigned
//! function calls replay with upstream's skip-signature sentinel.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::{
    ChatMessage, ImagePart, ProviderConfig, ProviderError, ProviderEvent, Usage, js_json,
    normalize_reasoning_effort,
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
}

fn invalid_request(message: impl Into<String>) -> ProviderError {
    ProviderError::HttpStatus {
        status: 400,
        body: message.into(),
        retry_after: None,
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

fn lower_media(image: &ImagePart) -> Result<Value, ProviderError> {
    let raw = image.url.trim();
    if let Some(rest) = raw.strip_prefix("data:") {
        let (header, data) = rest.split_once(',').ok_or_else(|| {
            invalid_request(
                "Gemini requires inline media (bytes or base64); url sources must be materialized first",
            )
        })?;
        let mime = header.split(';').next().unwrap_or_default();
        if mime.is_empty() {
            return Err(invalid_request(
                "Gemini requires inline media (bytes or base64); url sources must be materialized first",
            ));
        }
        return Ok(json!({
            "inlineData": {"mimeType": mime, "data": data},
        }));
    }
    Err(invalid_request(
        "Gemini requires inline media (bytes or base64); url sources must be materialized first",
    ))
}

pub(crate) fn build_body(input: &RequestBody<'_>) -> Result<Value, ProviderError> {
    let omit_ids = omits_function_call_ids(&input.config.model);
    let mut contents: Vec<Value> = Vec::new();
    let mut system: Vec<Value> = Vec::new();
    let mut call_names: HashMap<String, String> = HashMap::new();
    for (index, message) in input.messages.iter().enumerate() {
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
                if let Some(text) = message.content.as_deref()
                    && !text.is_empty()
                {
                    parts.push(json!({"text": text}));
                }
                if let Some(calls) = &message.tool_calls {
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
                        parts.push(json!({
                            "functionCall": Value::Object(function_call),
                            "thoughtSignature": SKIP_THOUGHT_SIGNATURE_VALIDATOR,
                        }));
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

    let mut generation = Map::new();
    if let Some(max_tokens) = input.max_output_tokens {
        generation.insert("maxOutputTokens".to_string(), json!(max_tokens));
    }
    generation.insert("temperature".to_string(), json!(input.temperature));
    if let Some(effort) = input.effort.and_then(normalize_reasoning_effort) {
        generation.insert(
            "thinkingConfig".to_string(),
            json!({"includeThoughts": true, "thinkingLevel": effort}),
        );
    }

    let mut body = Map::new();
    body.insert("contents".to_string(), Value::Array(contents));
    if !system.is_empty() {
        body.insert("systemInstruction".to_string(), json!({"parts": system}));
    }
    if !definitions.is_empty() {
        body.insert(
            "tools".to_string(),
            json!([{"functionDeclarations": definitions}]),
        );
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

#[derive(Default)]
pub(crate) struct GeminiStreamParser {
    finish_reason: Option<String>,
    prompt_block_reason: Option<String>,
    usage: Option<Value>,
    has_tool_calls: bool,
    next_tool_index: usize,
    seen_call_ids: HashSet<String>,
    finished: bool,
}

impl GeminiStreamParser {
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
                    return Err(stream_error(
                        "Gemini continued the response without a continuation token",
                    ));
                }
                if content_filtered(reason) {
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
                if part.get("inlineData").is_some() {
                    // Generated inline media is not represented by Stark's
                    // ProviderEvent surface yet.
                    continue;
                }
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    if text.is_empty() {
                        continue;
                    }
                    if part.get("thought").and_then(Value::as_bool) == Some(true) {
                        events.push(ProviderEvent::Reasoning(text.to_string()));
                    } else {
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
                    events.push(ProviderEvent::ToolCall {
                        index,
                        id: Some(id),
                        name: Some(name),
                        arguments: Some(js_json(&args)),
                    });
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
        {
            return Vec::new();
        }
        self.finished = true;
        let mut events = Vec::new();
        if let Some(usage) = self.usage.take() {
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
    let cost = usage
        .get("cost")
        .or_else(|| usage.get("total_cost"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    Usage {
        input_tokens,
        cached_tokens: cached,
        output_tokens,
        reasoning_tokens: thoughts,
        total_tokens,
        cost,
        cache_ttl: crate::usage_cache_ttl(usage),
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
            }],
        )];
        let body = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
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
            }],
        )];
        let error = build_body(&RequestBody {
            config: &config,
            messages: &messages,
            tools: &[],
            temperature: 0.0,
            effort: None,
            max_output_tokens: None,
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

        assert!(matches!(&events[0], ProviderEvent::Reasoning(text) if text == "think"));
        assert!(matches!(&events[1], ProviderEvent::Text(text) if text == "Hi"));
        assert!(matches!(
            &events[2],
            ProviderEvent::ToolCall {
                index: 0,
                id: Some(id),
                name: Some(name),
                arguments: Some(arguments),
            } if id == "call_1" && name == "read" && arguments == "{\"path\":\"a.txt\"}"
        ));
        assert!(matches!(
            &events[3],
            ProviderEvent::Usage(usage)
                if usage.input_tokens == 12
                    && usage.cached_tokens == 3
                    && usage.output_tokens == 5
                    && usage.reasoning_tokens == 1
                    && usage.total_tokens == 17
        ));
        assert!(matches!(
            &events[4],
            ProviderEvent::Done { finish_reason: Some(reason) } if reason == "tool-calls"
        ));
        assert_eq!(events.len(), 5);
    }
}
