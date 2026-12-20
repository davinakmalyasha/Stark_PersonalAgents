use std::pin::Pin;
use std::sync::LazyLock;

use eventsource_stream::Eventsource;
use futures_util::{Stream, StreamExt};
use serde::ser::{SerializeStruct, Serializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use thiserror::Error;

mod anthropic;
mod bedrock;
mod cache;
mod gemini;
mod responses;

#[derive(Debug, Clone)]
pub struct ProviderConfig {
    pub mode: String,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

/// Optional per-response output cap. Unset by default (Codex parity: the
/// gateway applies the model's own limit). Set `STARK_MAX_OUTPUT_TOKENS` only
/// to bound spend; the 402 handler otherwise adapts automatically.
fn max_output_tokens() -> Option<u64> {
    std::env::var("STARK_MAX_OUTPUT_TOKENS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|value| value.clamp(256, 65_536))
}

/// Optional reasoning effort, passed through to providers that support it.
/// Resolved per run from the agent config, never from a global env var.
fn normalize_reasoning_effort(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "minimal" => Some("minimal"),
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        _ => None,
    }
}

/// OpenRouter-style 402s state what the balance can cover: "…can only afford
/// 26688". Returns that number so the request can retry with an affordable cap.
fn affordable_output_tokens(body: &str) -> Option<u64> {
    let marker = "can only afford ";
    let start = body.find(marker)? + marker.len();
    let digits: String = body[start..]
        .chars()
        .take_while(|character| character.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// One-line credit error instead of the gateway's nested JSON dump.
fn credit_error(body: &str, affordable: Option<u64>) -> String {
    match affordable {
        Some(tokens) => format!(
            "OpenRouter: balance covers {tokens} output tokens. Reduce STARK_MAX_OUTPUT_TOKENS or top up credits."
        ),
        None => format!("OpenRouter rejected the request (402): {body}"),
    }
}

/// Extract the useful bit of a gateway error body.
fn gateway_message(body: &str) -> String {
    let value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let message = value
        .pointer("/error/message")
        .or_else(|| value.pointer("/error/0/message"))
        .or_else(|| value.get("message"))
        .and_then(Value::as_str)
        .unwrap_or(body)
        .trim();
    message.chars().take(400).collect()
}

/// Codes providers use for a hard account limit, not a transient 429. Codex
/// maps the same family to terminal `UsageLimitReached` / `QuotaExceeded`
/// (`codex-api/src/api_bridge.rs`).
const USAGE_LIMIT_CODES: [&str; 8] = [
    "usage_limit_reached",
    "usage_not_included",
    "insufficient_quota",
    "credit_balance_exhausted",
    "organization_spend_limit_exceeded",
    "project_spend_limit_exceeded",
    "organization_usage_limit_exceeded",
    "billing_hard_limit_reached",
];

fn is_usage_limit_body(body: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        let lower = body.to_ascii_lowercase();
        return USAGE_LIMIT_CODES.iter().any(|code| lower.contains(*code));
    };
    let mut candidates = Vec::new();
    if let Some(error) = value.get("error") {
        candidates.push(error);
        if let Some(first) = error.as_array().and_then(|items| items.first()) {
            candidates.push(first);
        }
    }
    candidates.push(&value);
    candidates.iter().any(|candidate| {
        ["type", "code"].iter().any(|key| {
            candidate
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|code| {
                    USAGE_LIMIT_CODES
                        .iter()
                        .any(|known| code.eq_ignore_ascii_case(known))
                })
        })
    })
}

fn usage_limit_message(status: u16, body: &str, retry_after: Option<RetryAfter>) -> String {
    let detail = gateway_message(body);
    let detail = if detail.is_empty() {
        "the provider reports no remaining quota".to_string()
    } else {
        detail
    };
    // Codex prints the reset time in local time (`protocol/src/error.rs`);
    // gateways advertise it as `resets_at` (epoch/RFC 3339) or `resets_in`.
    let reset = usage_reset_at(body).or_else(|| {
        retry_after.map(|advice| {
            chrono::Utc::now() + chrono::Duration::from_std(advice.remaining()).unwrap_or_default()
        })
    });
    let advice = match reset {
        Some(reset) => format!(" Try again at {}.", format_retry_time(reset)),
        None => " Try again later.".to_string(),
    };
    format!(
        "Usage limit reached (HTTP {status}). {detail}. Retrying will not help; check your plan/billing or switch providers.{advice}"
    )
}

/// Reset time advertised by a usage-limit response. Providers differ: some
/// send epoch seconds or an RFC 3339 string in `resets_at`, others a
/// `resets_in` second count.
fn usage_reset_at(body: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let value: Value = serde_json::from_str(body).ok()?;
    let mut candidates: Vec<&Value> = vec![&value];
    if let Some(error) = value.get("error") {
        candidates.push(error);
        if let Some(first) = error.as_array().and_then(|items| items.first()) {
            candidates.push(first);
        }
    }
    for candidate in candidates {
        if let Some(reset) = candidate.get("resets_at").and_then(parse_reset_value) {
            return Some(reset);
        }
        if let Some(secs) = candidate.get("resets_in").and_then(Value::as_i64) {
            return Some(chrono::Utc::now() + chrono::Duration::seconds(secs.max(0)));
        }
        if let Some(reset) = candidate.get("reset_at").and_then(parse_reset_value) {
            return Some(reset);
        }
    }
    None
}

fn parse_reset_value(value: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    if let Some(secs) = value.as_i64() {
        return chrono::DateTime::from_timestamp(secs, 0);
    }
    let text = value.as_str()?.trim();
    if let Ok(secs) = text.parse::<i64>() {
        return chrono::DateTime::from_timestamp(secs, 0);
    }
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|value| value.with_timezone(&chrono::Utc))
}

/// Codex's `format_retry_timestamp`: same-day resets show only the time,
/// later resets include the date.
fn format_retry_time(reset: chrono::DateTime<chrono::Utc>) -> String {
    let local = reset.with_timezone(&chrono::Local);
    let now = chrono::Local::now();
    if local.date_naive() == now.date_naive() {
        local.format("%-I:%M %p").to_string()
    } else {
        local.format("%b %-d, %Y %-I:%M %p").to_string()
    }
}

fn friendly_status(
    status: u16,
    body: &str,
    attempts: usize,
    retry_after: Option<RetryAfter>,
) -> String {
    let message = gateway_message(body);
    // Codex surfaces the server's advice instead of hiding it behind the
    // retry budget. Applies to the terminal 429 once retries are exhausted.
    let advice = retry_after
        .map(|advice| {
            format!(
                " The server asked to retry in {}s.",
                advice.remaining().as_secs().max(1)
            )
        })
        .unwrap_or_default();
    match status {
        401 | 403 => format!(
            "Authentication failed (HTTP {status}). Check the provider's key_env variable (OPENCODE_API_KEY / DEEPSEEK_API_KEY / OPENROUTER_API_KEY). {message}"
        ),
        404 => format!("Model or endpoint not found (HTTP 404). Check the model id. {message}"),
        402 => format!("Insufficient credits (HTTP 402). {message}"),
        408 => format!("Provider timed out (HTTP 408) after {attempts} attempt(s). {message}"),
        429 => format!("Rate limited (HTTP 429) after {attempts} attempt(s). {message}{advice}"),
        500..=599 => {
            format!("Provider unavailable (HTTP {status}) after {attempts} attempt(s). {message}")
        }
        400 => format!("Request rejected (HTTP 400). {message}"),
        _ => format!("Provider error (HTTP {status}). {message}"),
    }
}

/// The only models the Stark UI offers. Single-provider setup: everything
/// runs through opencode go; the dropdown is a curated shortlist, not a
/// provider matrix.
pub const CURATED_MODELS: &[(&str, &str)] = &[
    ("deepseek-v4.1-flash", "DeepSeek V4.1 Flash"),
    ("mimo-v2.6-flash", "MiMo V2.6 Flash"),
    ("mimo-v2.6-pro", "MiMo V2.6 Pro"),
    ("muse-spark-1.3-contributor", "Muse Spark 1.3 Contributor"),
];

/// Canonical opencode go model id for a requested id or alias. Unknown ids
/// pass through untouched so custom models keep working.
pub fn canonical_opencode_model(requested: &str) -> String {
    match requested {
        "deepseek/deepseek-v4.1-flash-1017"
        | "deepseek/deepseek-v4.1-flash"
        | "deepseek-v4.1-flash"
        | "deepseek-flash"
        | "deepseek:v4.1-flash" => "deepseek-v4.1-flash",
        "xiaomi/mimo-v2.6-flash" | "mimo-v2.6-flash" | "mimo-flash" => "mimo-v2.6-flash",
        "xiaomi/mimo-v2.6-pro" | "mimo-v2.6-pro" | "mimo-pro" => "mimo-v2.6-pro",
        "meta/muse-spark-1.3-contributor" | "muse-spark-1.3-contributor" => {
            "muse-spark-1.3-contributor"
        }
        _ => requested,
    }
    .to_string()
}

/// Wire protocol spoken to a provider. Selected from `providers.json`
/// `kind`; `openai-compatible` keeps the legacy Chat Completions surface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProviderProtocol {
    #[default]
    OpenAiChat,
    /// Native Anthropic Messages transport (beta headers enabled).
    AnthropicMessages,
    /// Anthropic Messages over plain HTTP+SSE for compatible hosts.
    AnthropicCompatible,
    /// OpenAI Responses (`/responses`) streaming protocol.
    OpenAiResponses,
    /// Google Gemini `generateContent` streaming protocol.
    Gemini,
    /// Amazon Bedrock Converse streaming protocol (AWS event stream).
    BedrockConverse,
}

impl ProviderProtocol {
    pub fn from_kind(kind: &str) -> Option<Self> {
        match kind.trim().to_ascii_lowercase().as_str() {
            "" | "openai-compatible" | "openai-chat" | "chat-completions" => Some(Self::OpenAiChat),
            "anthropic" => Some(Self::AnthropicMessages),
            "anthropic-compatible" | "anthropic-messages" | "messages" => {
                Some(Self::AnthropicCompatible)
            }
            "openai-responses" | "responses" | "open-responses" => Some(Self::OpenAiResponses),
            "gemini" | "google" | "google-generative-ai" | "generate-content" => Some(Self::Gemini),
            "amazon-bedrock" | "bedrock" | "bedrock-converse" | "converse" => {
                Some(Self::BedrockConverse)
            }
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai-compatible",
            Self::AnthropicMessages => "anthropic",
            Self::AnthropicCompatible => "anthropic-compatible",
            Self::OpenAiResponses => "openai-responses",
            Self::Gemini => "gemini",
            Self::BedrockConverse => "bedrock-converse",
        }
    }

    pub fn is_anthropic(self) -> bool {
        matches!(self, Self::AnthropicMessages | Self::AnthropicCompatible)
    }

    pub fn uses_bearer(self) -> bool {
        matches!(self, Self::OpenAiChat | Self::OpenAiResponses)
    }

    /// Request endpoint for this protocol and provider config.
    pub fn endpoint(self, config: &ProviderConfig) -> String {
        match self {
            Self::OpenAiChat => config.endpoint(),
            Self::AnthropicMessages => anthropic::endpoint(config, true),
            Self::AnthropicCompatible => anthropic::endpoint(config, false),
            Self::OpenAiResponses => responses::endpoint(config),
            Self::Gemini => gemini::endpoint(config),
            Self::BedrockConverse => bedrock::endpoint(config),
        }
    }

    pub fn headers(
        self,
        config: &ProviderConfig,
        body: &Value,
        session: Option<ProviderSession<'_>>,
    ) -> Vec<(&'static str, String)> {
        match self {
            Self::OpenAiChat => session_headers(config, session),
            Self::AnthropicMessages | Self::AnthropicCompatible => {
                anthropic::headers(config, body, self == Self::AnthropicMessages, session)
            }
            Self::OpenAiResponses => session_headers(config, session),
            Self::Gemini => {
                let mut headers = vec![("x-goog-api-key", config.api_key.clone())];
                headers.extend(session_headers(config, session));
                headers
            }
            Self::BedrockConverse => bedrock::headers(config, session),
        }
    }
}

/// Upstream `model.api.metadataKey`: OpenCode's hosted routes key native
/// metadata by the API's provider dialect; every other provider uses its own
/// provider id.
pub fn metadata_key(protocol: ProviderProtocol, config: &ProviderConfig) -> String {
    let mode = config.mode.as_str();
    if mode.eq_ignore_ascii_case("opencode") || mode.eq_ignore_ascii_case("opencode-go") {
        return match protocol {
            ProviderProtocol::AnthropicMessages | ProviderProtocol::AnthropicCompatible => {
                "anthropic".to_string()
            }
            ProviderProtocol::OpenAiResponses => "openai".to_string(),
            ProviderProtocol::Gemini => "google".to_string(),
            ProviderProtocol::OpenAiChat => mode.to_string(),
            ProviderProtocol::BedrockConverse => "bedrock".to_string(),
        };
    }
    if protocol == ProviderProtocol::BedrockConverse
        && matches!(
            mode.to_ascii_lowercase().as_str(),
            "amazon-bedrock" | "bedrock" | "bedrock-converse"
        )
    {
        return "bedrock".to_string();
    }
    mode.to_string()
}

impl ProviderConfig {
    /// Legacy constructor: environment variables supply the **key only**.
    /// Provider/base/model come from `.deep_agents/config/providers.json`
    /// (see `stark-config`); this fallback is OpenCode Go so a stale
    /// `STARK_PROVIDER=openrouter` in a workspace `.env` can never hijack it.
    pub fn from_env() -> Self {
        Self {
            mode: "opencode".to_string(),
            base_url: "https://opencode.ai/zen/go/v1".to_string(),
            api_key: first_env(&["OPENCODE_API_KEY", "DEEPSEEK_API_KEY"]).unwrap_or_default(),
            model: "deepseek-v4.1-flash".to_string(),
        }
    }

    pub fn resolve_model(&self, requested: &str) -> String {
        let requested = requested.trim();
        if requested.is_empty() || requested.eq_ignore_ascii_case("Automatic Fallback") {
            return self.model.clone();
        }
        if self.mode.as_str() == "opencode" {
            return canonical_opencode_model(requested);
        }
        if matches!(self.mode.as_str(), "command" | "openrouter") {
            // Curated bare ids map to gateway slugs; unknown ids pass through.
            match requested {
                "deepseek-v4.1-flash" | "deepseek-flash" | "deepseek:v4.1-flash" => {
                    return self.model.clone();
                }
                "mimo-v2.6-flash" | "mimo-flash" => {
                    return "xiaomi/mimo-v2.6-flash".to_string();
                }
                "mimo-v2.6-pro" | "mimo-pro" => {
                    return "xiaomi/mimo-v2.6-pro".to_string();
                }
                "muse-spark-1.3-contributor" => {
                    return "meta/muse-spark-1.3-contributor".to_string();
                }
                _ => {}
            }
            return requested.to_string();
        }
        requested.to_string()
    }

    pub fn endpoint(&self) -> String {
        let base = self.base_url.trim_end_matches('/');
        if base.ends_with("/chat/completions") {
            base.to_string()
        } else {
            format!("{base}/chat/completions")
        }
    }

    pub fn has_key(&self) -> bool {
        !self.api_key.trim().is_empty()
    }
}

fn first_env(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FunctionCall,
    /// Exact OpenAI custom-tool options line (`// @options: ...`) replayed for
    /// a freeform call. Never sent on the function-tool wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_header: Option<String>,
    /// Provider-native replay state for this call (e.g. Gemini
    /// `thoughtSignature`). Never serialized on provider tool-call wire shapes.
    #[serde(skip)]
    pub native: Option<NativeContent>,
    /// True when the provider executed this tool (Anthropic server tools).
    #[serde(skip)]
    pub provider_executed: bool,
    /// Result returned by a provider-executed tool.
    #[serde(skip)]
    pub hosted_result: Option<Box<HostedToolResult>>,
}

impl ToolCall {
    pub fn function(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            kind: "function".to_string(),
            function: FunctionCall {
                name: name.into(),
                arguments: arguments.into(),
            },
            custom_header: None,
            native: None,
            provider_executed: false,
            hosted_result: None,
        }
    }

    pub fn with_custom_header(mut self, header: Option<&str>) -> Self {
        self.custom_header = header.map(str::to_string);
        self
    }

    pub fn with_native(mut self, native: Option<NativeContent>) -> Self {
        self.native = native;
        self
    }

    pub fn with_provider_executed(mut self, provider_executed: bool) -> Self {
        self.provider_executed = provider_executed;
        self
    }

    pub fn with_hosted_result(mut self, hosted_result: Option<HostedToolResult>) -> Self {
        self.hosted_result = hosted_result.map(Box::new);
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImagePart {
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// Declared media type (upstream `MediaPart.media.mediaType`). A tool-file
    /// MIME declaration wins over a data URL's own prefix, and remote `url`
    /// sources need it because the URI carries no format. Existing serialized
    /// parts omit it and fall back to the data URL prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// Provider-native replay metadata for an assistant-generated media part
    /// (e.g. Gemini `thoughtSignature`). Never serialized on wire images.
    #[serde(skip)]
    pub native: Option<NativeContent>,
}

impl ImagePart {
    pub fn new(url: impl Into<String>, note: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            note: note.into(),
            mime_type: None,
            native: None,
        }
    }

    pub fn with_mime_type(mut self, mime: impl Into<String>) -> Self {
        self.mime_type = Some(mime.into());
        self
    }
}

/// Parse upstream `Media.parseDataUrl`: `data:<mime>(;...)*;base64,<payload>`.
pub(crate) fn parse_data_url(url: &str) -> Option<(&str, &str)> {
    let url = url.trim();
    if !url
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
    {
        return None;
    }
    let rest = &url[5..];
    let (header, data) = rest.split_once(',')?;
    let mut segments = header.split(';');
    let mime = segments.next()?.trim();
    if mime.is_empty() || !segments.any(|part| part.trim().eq_ignore_ascii_case("base64")) {
        return None;
    }
    Some((mime, data))
}

/// Effective media type of an `ImagePart`: a declared `mime_type` wins over a
/// data URL's own prefix, matching upstream `Media.fromToolFile`.
pub(crate) fn image_effective_mime(image: &ImagePart) -> Option<String> {
    if let Some(mime) = image
        .mime_type
        .as_deref()
        .map(str::trim)
        .filter(|mime| !mime.is_empty())
    {
        return Some(mime.to_string());
    }
    parse_data_url(&image.url).map(|(mime, _)| mime.to_string())
}

/// Inline bytes as base64 for a data URL or raw base64 with a declared MIME.
pub(crate) fn image_inline_parts(image: &ImagePart) -> Option<(String, String)> {
    let url = image.url.trim();
    if let Some((mime, data)) = parse_data_url(url) {
        let mime = image
            .mime_type
            .as_deref()
            .map(str::trim)
            .filter(|mime| !mime.is_empty())
            .unwrap_or(mime);
        return Some((mime.to_string(), data.to_string()));
    }
    if let Some(mime) = image
        .mime_type
        .as_deref()
        .map(str::trim)
        .filter(|mime| !mime.is_empty())
        && !url.is_empty()
        && !url.contains("://")
        && !url
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
    {
        return Some((mime.to_string(), url.to_string()));
    }
    None
}

/// Remote `url` source (upstream `Media.Asset.source.type == "url"`).
pub(crate) fn image_remote_url(image: &ImagePart) -> Option<String> {
    let url = image.url.trim();
    if url.is_empty() || parse_data_url(url).is_some() {
        return None;
    }
    if url.contains("://") || url.starts_with("http://") || url.starts_with("https://") {
        return Some(url.to_string());
    }
    None
}

/// Upstream `Asset.inline().dataUrl`: lowercased media type, base64 payload.
pub(crate) fn normalized_data_url(mime: &str, data: &str) -> String {
    format!("data:{};base64,{}", mime.to_ascii_lowercase(), data)
}

/// One timed transcription segment or word (upstream
/// `TranscriptionSegment`/`Generate.TranscriptionTiming`).
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptionTiming {
    pub text: String,
    pub start_seconds: f64,
    pub end_seconds: f64,
}

impl TranscriptionTiming {
    pub fn json(&self) -> Value {
        serde_json::json!({
            "text": self.text,
            "startSeconds": self.start_seconds,
            "endSeconds": self.end_seconds,
        })
    }
}

/// Result of an OpenAI-compatible transcription request.
#[derive(Debug, Clone, Default)]
pub struct TranscriptionOutput {
    pub text: String,
    pub language: Option<String>,
    pub duration: Option<f64>,
    pub segments: Option<Vec<TranscriptionTiming>>,
    pub words: Option<Vec<TranscriptionTiming>>,
}

/// One reasoning part of an assistant message.
///
/// `native` mirrors upstream `SessionMessage.AssistantReasoning.native`:
/// flat provider-owned replay state (an Anthropic thinking `signature` /
/// `redactedData`, or a Responses `itemId` / `reasoningEncryptedContent`).
/// `provider` and `model` identify the route that produced it so replay
/// follows upstream `canReplay` (same model and provider only).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReasoningPart {
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<Value>,
    /// Native metadata attached when the reasoning part opened, kept so
    /// durable event replay can reproduce `reasoning-start` metadata even
    /// after `reasoning-end` merges additional state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_start: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Route metadata key that produced `native` (upstream `metadataKey`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_key: Option<String>,
}

fn native_scope_matches(
    provider: &Option<String>,
    model: &Option<String>,
    metadata_key: &Option<String>,
    config: &ProviderConfig,
    current_key: &str,
) -> bool {
    if let (Some(provider), Some(model)) = (provider, model)
        && (provider != &config.mode || model != &config.model)
    {
        return false;
    }
    metadata_key.as_deref().is_none_or(|key| key == current_key)
}

impl ReasoningPart {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            native: None,
            native_start: None,
            provider: None,
            model: None,
            metadata_key: None,
        }
    }

    pub fn with_native(mut self, native: Value) -> Self {
        self.native = Some(native);
        self
    }

    pub fn with_scope(
        mut self,
        provider: impl Into<String>,
        model: impl Into<String>,
        metadata_key: impl Into<String>,
    ) -> Self {
        self.provider = Some(provider.into());
        self.model = Some(model.into());
        self.metadata_key = Some(metadata_key.into());
        self
    }

    pub fn can_replay(&self, config: &ProviderConfig, metadata_key: &str) -> bool {
        native_scope_matches(
            &self.provider,
            &self.model,
            &self.metadata_key,
            config,
            metadata_key,
        )
    }

    pub fn thought_signature(&self, config: &ProviderConfig, metadata_key: &str) -> Option<&str> {
        if !self.can_replay(config, metadata_key) {
            return None;
        }
        self.native
            .as_ref()?
            .get("thoughtSignature")
            .and_then(Value::as_str)
    }
}

/// Provider-native replay state attached to a non-reasoning assistant part
/// (the flattened text content or one tool call), scoped to the route that
/// produced it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NativeContent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_key: Option<String>,
}

impl NativeContent {
    pub fn new(
        native: Value,
        provider: impl Into<String>,
        model: impl Into<String>,
        metadata_key: impl Into<String>,
    ) -> Self {
        Self {
            native: Some(native),
            provider: Some(provider.into()),
            model: Some(model.into()),
            metadata_key: Some(metadata_key.into()),
        }
    }

    pub fn can_replay(&self, config: &ProviderConfig, metadata_key: &str) -> bool {
        self.native.is_some()
            && native_scope_matches(
                &self.provider,
                &self.model,
                &self.metadata_key,
                config,
                metadata_key,
            )
    }

    pub fn thought_signature(&self, config: &ProviderConfig, metadata_key: &str) -> Option<&str> {
        if !self.can_replay(config, metadata_key) {
            return None;
        }
        self.native
            .as_ref()?
            .get("thoughtSignature")
            .and_then(Value::as_str)
    }
}

/// Provider-keyed native metadata (upstream `NativeMetadata`). Stark's
/// internal parts store the flat per-provider state because a replayable
/// part is scoped to the current route by [`ReasoningPart::can_replay`].
pub type NativeMetadata = Map<String, Value>;

/// Provider-generated compaction checkpoint part (upstream `CompactionPart`
/// summary variant). Emitted by native in-band compaction protocols such as
/// Anthropic Messages and replayed only to the originating provider/API.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatCompaction {
    pub provider: String,
    pub id: Option<String>,
    pub text: Option<String>,
    pub encrypted: Option<String>,
}

impl ChatCompaction {
    pub fn summary(provider: impl Into<String>, text: Option<String>) -> Self {
        Self {
            provider: provider.into(),
            id: None,
            text,
            encrypted: None,
        }
    }

    pub fn encrypted(
        provider: impl Into<String>,
        id: Option<String>,
        encrypted: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            id,
            text: None,
            encrypted: Some(encrypted.into()),
        }
    }
}

/// Result payload of a provider-executed (hosted) tool such as Anthropic
/// `web_search_tool_result`.
#[derive(Debug, Clone, PartialEq)]
pub struct HostedToolResult {
    pub content: Value,
    pub is_error: bool,
    /// Upstream `ToolResultValue.type` when it is not `json`/`error`
    /// (e.g. Responses hosted image results use `content`).
    pub result_type: Option<String>,
    /// Route metadata key that produced the hosted result (upstream
    /// `NativeMetadata` key, e.g. `openai`/`xai`). Replay only matches the
    /// same route key.
    pub metadata_key: Option<String>,
    /// Irreducible replay metadata (upstream `ToolResultPart.native`, e.g.
    /// Anthropic `{blockType, result}` or Responses `{itemId}`).
    pub native: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImagePart>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning: Vec<ReasoningPart>,
    /// Provider-native replay state for the message's flattened text content
    /// (e.g. Gemini visible-text `thoughtSignature`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_native: Option<NativeContent>,
    /// Native in-band compaction checkpoint part on an assistant message.
    #[serde(skip)]
    pub compaction: Option<Box<ChatCompaction>>,
}

impl Serialize for ChatMessage {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let has_reasoning =
            self.role == "assistant" && self.reasoning.iter().any(|part| !part.text.is_empty());
        let mut state =
            serializer.serialize_struct("ChatMessage", if has_reasoning { 6 } else { 5 })?;
        state.serialize_field("role", &self.role)?;
        if self.images.is_empty() {
            if let Some(content) = &self.content {
                state.serialize_field("content", content)?;
            } else if self.role == "assistant" && self.tool_calls.is_some() {
                // OpenCode lowers a textless tool-call turn to `content: null`.
                state.serialize_field("content", &Value::Null)?;
            } else if has_reasoning {
                // A reasoning-only replayed assistant message keeps an empty
                // text content beside its reasoning field.
                state.serialize_field("content", &json!(""))?;
            }
        } else {
            let mut parts = Vec::new();
            let mut text = self.content.clone().unwrap_or_default();
            for image in &self.images {
                if !image.note.is_empty() {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str("- ");
                    text.push_str(&image.note);
                }
            }
            if !text.is_empty() {
                parts.push(json!({"type": "text", "text": text}));
            }
            for image in &self.images {
                parts.push(json!({
                    "type": "image_url",
                    "image_url": {"url": image.url},
                }));
            }
            state.serialize_field("content", &parts)?;
        }
        if let Some(tool_calls) = &self.tool_calls {
            state.serialize_field("tool_calls", tool_calls)?;
        }
        if let Some(tool_call_id) = &self.tool_call_id {
            state.serialize_field("tool_call_id", tool_call_id)?;
        }
        if let Some(name) = &self.name {
            state.serialize_field("name", name)?;
        }
        if has_reasoning {
            // Upstream OpenAI Chat replays canonical reasoning as
            // `reasoning_content` by default (configured/custom fields and
            // structured reasoning details are not represented here yet).
            let reasoning: String = self
                .reasoning
                .iter()
                .map(|part| part.text.as_str())
                .collect();
            state.serialize_field("reasoning_content", &reasoning)?;
        }
        state.end()
    }
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self::text("system", content)
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::text("user", content)
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::text("assistant", content)
    }

    pub fn assistant_tool_calls(content: Option<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: "assistant".to_string(),
            content,
            tool_calls: Some(tool_calls),
            tool_call_id: None,
            name: None,
            images: Vec::new(),
            reasoning: Vec::new(),
            text_native: None,
            compaction: None,
        }
    }

    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".to_string(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
            name: None,
            images: Vec::new(),
            reasoning: Vec::new(),
            text_native: None,
            compaction: None,
        }
    }

    fn text(role: &str, content: impl Into<String>) -> Self {
        Self {
            role: role.to_string(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            images: Vec::new(),
            reasoning: Vec::new(),
            text_native: None,
            compaction: None,
        }
    }

    pub fn user_with_images(content: impl Into<String>, images: Vec<ImagePart>) -> Self {
        Self {
            role: "user".to_string(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            images,
            reasoning: Vec::new(),
            text_native: None,
            compaction: None,
        }
    }

    pub fn with_reasoning(mut self, reasoning: Vec<ReasoningPart>) -> Self {
        self.reasoning = reasoning;
        self
    }

    pub fn with_text_native(mut self, native: Option<NativeContent>) -> Self {
        self.text_native = native;
        self
    }

    pub fn with_compaction(mut self, compaction: Option<ChatCompaction>) -> Self {
        self.compaction = compaction.map(Box::new);
        self
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    /// Full prompt context size in tokens when distinct from `input_tokens`
    /// (upstream `Usage.contextTokens`, e.g. Anthropic's answering iteration).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    /// Input tokens written to the provider's prompt cache (upstream
    /// `Usage.cacheWriteInputTokens`).
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub cost: f64,
    /// True when `cost` came from the provider (including an authoritative
    /// zero), rather than from catalog pricing.
    #[serde(default)]
    pub cost_from_provider: bool,
    /// Provider-reported lifetime of new cache writes (Anthropic
    /// `cache_creation` or OpenAI `cache_write_tokens_details`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl: Option<String>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ModelPricing {
    /// USD per million input tokens.
    pub input: f64,
    /// USD per million cached input tokens.
    pub cached_input: f64,
    /// USD per million cache-write input tokens.
    pub cache_write_input: f64,
    /// USD per million output tokens.
    pub output: f64,
}

impl ModelPricing {
    pub fn cost(&self, usage: &Usage) -> f64 {
        let cached = usage.cached_tokens.min(usage.input_tokens);
        let cache_write = usage
            .cache_write_tokens
            .min(usage.input_tokens.saturating_sub(cached));
        let miss = usage
            .input_tokens
            .saturating_sub(cached)
            .saturating_sub(cache_write);
        (miss as f64 * self.input
            + cached as f64 * self.cached_input
            + cache_write as f64 * self.cache_write_input
            + usage.output_tokens as f64 * self.output)
            / 1_000_000.0
    }
}

/// Pricing is provider-reported when available. When it is not, this reads
/// optional per-model or global USD-per-million overrides.
pub fn pricing_for(model: &str) -> ModelPricing {
    let key: String = model
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    let price = |suffix: &str| {
        std::env::var(format!("STARK_PRICING_{key}_{suffix}"))
            .ok()
            .or_else(|| std::env::var(format!("STARK_PRICING_{suffix}")).ok())
            .and_then(|value| value.trim().parse::<f64>().ok())
            .filter(|value| *value >= 0.0)
            .unwrap_or(0.0)
    };
    ModelPricing {
        input: price("INPUT"),
        cached_input: price("CACHED_INPUT"),
        cache_write_input: price("CACHE_WRITE"),
        output: price("OUTPUT"),
    }
}

/// Normalized request tool choice (upstream `ToolChoice`): a mode or a single
/// forced tool, with optional parallel-tool suppression carried by providers
/// that support it (Anthropic).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ToolChoice {
    Auto {
        disable_parallel_tool_use: Option<bool>,
    },
    None {
        disable_parallel_tool_use: Option<bool>,
    },
    Required {
        disable_parallel_tool_use: Option<bool>,
    },
    Tool {
        name: String,
        disable_parallel_tool_use: Option<bool>,
    },
}

pub(crate) fn parse_tool_choice(value: &Value) -> Result<ToolChoice, ProviderError> {
    let invalid = |message: String| ProviderError::HttpStatus {
        status: 400,
        body: message,
        retry_after: None,
        retryable: None,
    };
    let parse_mode = |mode: &str, disable: Option<bool>| match mode {
        "auto" => Ok(ToolChoice::Auto {
            disable_parallel_tool_use: disable,
        }),
        "none" => Ok(ToolChoice::None {
            disable_parallel_tool_use: disable,
        }),
        "required" => Ok(ToolChoice::Required {
            disable_parallel_tool_use: disable,
        }),
        other => Err(invalid(format!(
            "toolChoice must be auto, none, required or a tool choice object, got '{other}'"
        ))),
    };
    match value {
        Value::String(mode) => parse_mode(mode, None),
        Value::Object(object) => {
            let kind = object
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("toolChoice.type must be a string".to_string()))?;
            let disable = match object.get("disableParallelToolUse") {
                None | Some(Value::Null) => None,
                Some(Value::Bool(value)) => Some(*value),
                Some(_) => {
                    return Err(invalid(
                        "toolChoice.disableParallelToolUse must be a boolean".to_string(),
                    ));
                }
            };
            if kind == "tool" {
                let name = object
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid("toolChoice.name must be a string".to_string()))?;
                return Ok(ToolChoice::Tool {
                    name: name.to_string(),
                    disable_parallel_tool_use: disable,
                });
            }
            parse_mode(kind, disable)
        }
        _ => Err(invalid("toolChoice must be a string or object".to_string())),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProviderEvent {
    Text(String),
    /// Opens a text part with optional flat provider-native metadata
    /// (upstream `text-start`).
    TextStart {
        native: Option<Value>,
    },
    /// Merges native metadata into the active text part (upstream
    /// `text-delta` native; canonical `session.text.ended` carries it).
    TextMeta {
        native: Value,
    },
    /// Closes the current text part. `native` merges over the state captured
    /// while open; `text` is the authoritative complete text when present.
    TextEnd {
        native: Option<Value>,
        text: Option<String>,
    },
    Reasoning(String),
    /// Opens a reasoning part with optional flat provider-native metadata
    /// (upstream `reasoning-start`, e.g. Anthropic signature/redactedData or
    /// Responses item id + encrypted content).
    ReasoningStart {
        native: Option<Value>,
    },
    /// Closes the current reasoning part. `native` merges over the state
    /// captured on start; `text` is the authoritative complete text when the
    /// provider reports one on end (upstream `reasoning-end`).
    ReasoningEnd {
        native: Option<Value>,
        text: Option<String>,
    },
    ToolCall {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments: Option<String>,
        provider_executed: bool,
    },
    /// Attaches flat native metadata to the accumulated tool call at `index`
    /// (upstream `tool-call` native; canonical `session.tool.called` carries it).
    ToolCallMeta {
        index: usize,
        native: Value,
    },
    /// A raw OpenAI custom-tool chunk, flattened into JSON arguments by the
    /// provider's freeform stream adapter.
    CustomTool {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        input: Option<String>,
    },
    /// The final parsed arguments and exact custom-tool header for one call.
    ToolCallFinal {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments: String,
        header: Option<String>,
        provider_executed: bool,
    },
    /// Complete provider-executed (hosted) tool result emitted inside the
    /// stream (Anthropic server tool result blocks).
    ToolResult {
        id: String,
        name: String,
        content: Box<Value>,
        is_error: bool,
        result_type: Option<String>,
        native: Option<Box<Value>>,
    },
    /// Native compaction checkpoint block (Anthropic summary compaction or
    /// OpenAI Responses encrypted compaction item).
    Compaction {
        provider: String,
        id: Option<String>,
        text: Option<String>,
        encrypted: Option<String>,
    },
    /// Provider-generated media output (e.g. Gemini inline image) emitted
    /// inside the stream with optional replay metadata.
    Media(Box<ProviderMedia>),
    Usage(Usage),
    Done {
        finish_reason: Option<String>,
    },
}

/// Explicit `/responses/compact` replacement window and usage.
#[derive(Debug, Clone)]
pub struct CompactionResponse {
    pub messages: Vec<ChatMessage>,
    pub usage: Option<Usage>,
}

/// Trigger checkpoint response (`compaction_trigger`) and response id.
#[derive(Debug, Clone)]
pub struct CompactionCheckpointResponse {
    pub checkpoint: ChatCompaction,
    pub response_id: String,
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderMedia {
    pub mime_type: String,
    pub data: String,
    /// Flat provider-native metadata (e.g. Gemini `thoughtSignature`).
    pub native: Option<Value>,
}

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error(
        "missing API key; add OPENCODE_API_KEY to D:\\StarkData\\.env (or configure providers in Settings → Agents)"
    )]
    MissingApiKey,
    #[error("{body}")]
    HttpStatus {
        status: u16,
        body: String,
        /// Server retry advice captured when the response arrived.
        retry_after: Option<RetryAfter>,
        /// Provider `x-should-retry` answer for a failed response
        /// (upstream `retryHint`); overrides the status default.
        retryable: Option<bool>,
    },
    #[error("{0}")]
    UsageLimit(String),
    #[error("provider request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("{0}")]
    Transport(String),
    #[error("provider stream failed: {message}")]
    Stream {
        message: String,
        /// Server retry advice captured from the streamed error frame.
        retry_after: Option<RetryAfter>,
    },
    /// A response stopped by the provider's content filter. Codex models this
    /// as its own typed error so the turn can record guidance before retrying.
    #[error("stream disconnected before completion: {0}")]
    ContentFilter(String),
    /// The provider stream violated its protocol or carried malformed tool
    /// input (upstream `AIError.InvalidOutput`). Terminal: retrying the same
    /// response cannot fix it.
    #[error("{message}")]
    InvalidOutput {
        message: String,
        status: Option<u16>,
    },
    #[error("provider returned invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
}

impl ProviderError {
    /// A stream failure with no server advice. Call sites that have an SSE
    /// error frame attach `retry_after` directly.
    fn stream(message: impl Into<String>) -> Self {
        Self::Stream {
            message: message.into(),
            retry_after: None,
        }
    }

    /// Terminal errors never retry: auth, not-found, bad request, quota,
    /// invalid payload. Everything else (transport, stream, 408/425/429/5xx)
    /// is transient.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::MissingApiKey | Self::UsageLimit(_) => false,
            // A malformed stream chunk is a transport failure, not a terminal
            // request error. Codex classifies `Json` as retryable too.
            Self::Json(_)
            | Self::Request(_)
            | Self::Transport(_)
            | Self::Stream { .. }
            | Self::ContentFilter(_) => true,
            Self::InvalidOutput { .. } => false,
            Self::HttpStatus {
                status, retryable, ..
            } => retryable.unwrap_or(matches!(
                status,
                408 | 425 | 429 | 500 | 502 | 503 | 504 | 529
            )),
        }
    }

    pub fn is_terminal(&self) -> bool {
        !self.is_retryable()
    }

    /// True when the provider's content filter stopped the response. The turn
    /// loop records Codex's `<content_filter_guidance>` fragment before it
    /// retries.
    pub fn is_content_filter(&self) -> bool {
        matches!(self, Self::ContentFilter(_))
    }

    /// Server-advised delay wins over local backoff: the captured deadline is
    /// honored as-is (Codex parity), and elapsed time is not restarted when the
    /// error is passed between callers. Otherwise exponential backoff with
    /// jitter applies. Returns `None` for terminal errors.
    pub fn retry_delay(&self, attempt: u64) -> Option<std::time::Duration> {
        if !self.is_retryable() {
            return None;
        }
        match self {
            Self::HttpStatus {
                body, retry_after, ..
            } => {
                if let Some(retry_after) = retry_after {
                    return Some(retry_after.remaining());
                }
                if let Some(retry_after) = RetryAfter::from_body(body) {
                    return Some(retry_after.remaining());
                }
            }
            Self::Stream {
                message,
                retry_after,
            } => {
                if let Some(retry_after) = retry_after {
                    return Some(retry_after.remaining());
                }
                // SSE error frames carry the advice in the frame body.
                if let Some(retry_after) = RetryAfter::from_body(message) {
                    return Some(retry_after.remaining());
                }
            }
            _ => {}
        }
        Some(backoff_delay(attempt))
    }
}

/// Retry budget for the HTTP handshake. Defaults match the reference
/// implementation (4 request retries, 5 stream retries).
pub fn request_max_retries() -> u64 {
    std::env::var("STARK_REQUEST_MAX_RETRIES")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(4)
}

pub fn stream_max_retries() -> u64 {
    std::env::var("STARK_STREAM_MAX_RETRIES")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(5)
}

/// Idle timeout for SSE streams. Default 300s.
pub fn stream_idle_timeout() -> std::time::Duration {
    let secs = std::env::var("STARK_STREAM_IDLE_TIMEOUT_SEC")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(300);
    std::time::Duration::from_secs(secs.max(1))
}

/// Exponential backoff starting at 200ms, doubling per attempt, ±10% jitter.
/// Attempts 0 and 1 both use the initial delay.
pub fn backoff_delay(attempt: u64) -> std::time::Duration {
    let exp = 2f64.powi(attempt.saturating_sub(1) as i32);
    let base = 200f64 * exp;
    // Jitter without pulling in rand: hash the attempt + nanos.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as f64)
        .unwrap_or(0.0);
    let jitter = 0.9 + (nanos % 1000.0) / 1000.0 * 0.2;
    std::time::Duration::from_millis((base * jitter) as u64)
}

/// Server retry advice captured once as an absolute deadline. Codex keeps the
/// same shape (`RetryAfter(Instant)`), so passing the error between callers
/// cannot restart the clock and no clamp shortens the server's ask.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetryAfter(std::time::Instant);

/// Provider `x-should-retry` answer for a failed response (upstream
/// `retryHint`): only meaningful on HTTP failures, not after a success.
fn retry_hint_from_headers(headers: &reqwest::header::HeaderMap) -> Option<bool> {
    match headers
        .get("x-should-retry")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
    {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    }
}

impl RetryAfter {
    /// Captures an interval measured from receipt of the server's advice.
    pub fn from_delay(delay: std::time::Duration) -> Option<Self> {
        std::time::Instant::now().checked_add(delay).map(Self)
    }

    /// Reads either nonnegative delay seconds or an HTTP date, exactly like
    /// Codex's `RetryAfter::from_header`. No local clamp.
    pub fn from_header(value: &str) -> Option<Self> {
        // Sample the clock first so a scheduling pause cannot shorten the
        // server's deadline.
        let received_at = std::time::Instant::now();
        let value = value.trim();
        if value.is_empty() {
            return None;
        }
        let delay = if value.bytes().all(|byte| byte.is_ascii_digit()) {
            std::time::Duration::from_secs(value.parse().ok()?)
        } else {
            let date = httpdate::parse_http_date(value).ok()?;
            date.duration_since(std::time::SystemTime::now())
                .unwrap_or_default()
        };
        received_at.checked_add(delay).map(Self)
    }

    pub fn from_headers(headers: &reqwest::header::HeaderMap) -> Option<Self> {
        let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
        Self::from_header(value)
    }

    /// Reads gateways that embed the advice in the response body. Explicit
    /// units only — `retry_after_ms` (milliseconds), `retry_after_seconds`
    /// (seconds), and `retry_after` (seconds, the OpenAI convention). No
    /// value heuristic and no cap.
    pub fn from_body(body: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(body).ok()?;
        Self::from_value(&value)
    }

    /// Same as `from_body` for an already-parsed chunk (SSE error frames).
    pub fn from_value(value: &Value) -> Option<Self> {
        let mut candidates: Vec<&Value> = vec![value];
        if let Some(error) = value.get("error") {
            candidates.push(error);
            if let Some(first) = error.as_array().and_then(|items| items.first()) {
                candidates.push(first);
            }
        }
        candidates
            .into_iter()
            .find_map(delay_in_value)
            .and_then(Self::from_delay)
    }

    pub fn deadline(self) -> std::time::Instant {
        self.0
    }

    pub fn remaining(self) -> std::time::Duration {
        self.0.saturating_duration_since(std::time::Instant::now())
    }
}

fn delay_in_value(value: &Value) -> Option<std::time::Duration> {
    if let Some(ms) = value.get("retry_after_ms").and_then(Value::as_u64) {
        return Some(std::time::Duration::from_millis(ms));
    }
    if let Some(seconds) = value.get("retry_after_seconds").and_then(Value::as_u64) {
        return Some(std::time::Duration::from_secs(seconds));
    }
    value
        .get("retry_after")
        .and_then(Value::as_u64)
        .map(std::time::Duration::from_secs)
}

pub type EventStream = Pin<Box<dyn Stream<Item = Result<ProviderEvent, ProviderError>> + Send>>;

#[derive(Debug, Clone, Default)]
pub struct Completion {
    pub text: String,
    pub usage: Usage,
}

#[derive(Clone)]
pub struct Provider {
    client: reqwest::Client,
    config: ProviderConfig,
    protocol: ProviderProtocol,
    /// Optional second provider used when the primary handshake fails or its
    /// circuit is open. The fallback keeps its own base URL, key, and model.
    fallback: Option<ProviderConfig>,
    fallback_protocol: ProviderProtocol,
    /// OpenCode freeform formats this model advertises (`text`, `lark`,
    /// `regex`). Empty keeps JSON function tools.
    freeform: Vec<String>,
}

#[derive(Clone, Copy, Debug)]
struct CircuitState {
    failures: u32,
    opened_at: Option<std::time::Instant>,
}

static CIRCUITS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, CircuitState>>,
> = std::sync::OnceLock::new();
const CIRCUIT_THRESHOLD: u32 = 3;
const CIRCUIT_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(60);

fn circuits() -> &'static std::sync::Mutex<std::collections::HashMap<String, CircuitState>> {
    CIRCUITS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn circuit_key(protocol: ProviderProtocol, config: &ProviderConfig) -> String {
    format!(
        "{}|{}|{}|{}",
        protocol.as_str(),
        config.mode,
        config.base_url,
        config.model
    )
}

fn circuit_open(key: &str) -> bool {
    let Ok(mut circuits) = circuits().lock() else {
        return false;
    };
    let Some(state) = circuits.get_mut(key) else {
        return false;
    };
    if let Some(opened) = state.opened_at {
        if opened.elapsed() < CIRCUIT_COOLDOWN {
            return true;
        }
        // Half-open: allow one probe after the cooldown.
        state.opened_at = None;
        state.failures = 0;
    }
    false
}

fn record_failure(key: &str) {
    if let Ok(mut circuits) = circuits().lock() {
        let state = circuits.entry(key.to_string()).or_insert(CircuitState {
            failures: 0,
            opened_at: None,
        });
        state.failures = state.failures.saturating_add(1);
        if state.failures >= CIRCUIT_THRESHOLD {
            state.opened_at = Some(std::time::Instant::now());
        }
    }
}

fn record_success(key: &str) {
    if let Ok(mut circuits) = circuits().lock() {
        circuits.remove(key);
    }
}

/// Context windows reported by the provider's `/models` endpoint. Populated at
/// startup so compaction uses the real window instead of a hardcoded guess.
static MODEL_CONTEXTS: std::sync::OnceLock<
    std::sync::RwLock<std::collections::HashMap<String, usize>>,
> = std::sync::OnceLock::new();

fn model_contexts() -> &'static std::sync::RwLock<std::collections::HashMap<String, usize>> {
    MODEL_CONTEXTS.get_or_init(|| std::sync::RwLock::new(std::collections::HashMap::new()))
}

/// Real context window for a model, when the provider reported one.
pub fn context_window(model: &str) -> Option<usize> {
    model_contexts()
        .read()
        .ok()
        .and_then(|map| map.get(model).copied())
}

pub fn remember_context_window(model: &str, window: usize) {
    if window == 0 || model.trim().is_empty() {
        return;
    }
    if let Ok(mut map) = model_contexts().write() {
        map.insert(model.to_string(), window);
    }
}

/// Parse OpenAI/OpenRouter model lists into `(id, context window)` pairs.
fn parse_model_windows(value: &Value) -> Vec<(String, usize)> {
    let models = value
        .get("data")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut windows = Vec::new();
    for model in models {
        let Some(id) = model.get("id").and_then(Value::as_str) else {
            continue;
        };
        let window = model
            .get("context_length")
            .or_else(|| model.get("max_context_length"))
            .or_else(|| {
                model
                    .get("top_provider")
                    .and_then(|provider| provider.get("context_length"))
            })
            .and_then(Value::as_u64)
            .filter(|value| *value > 0);
        if let Some(window) = window {
            windows.push((id.to_string(), window as usize));
        }
    }
    windows
}

/// Routing/cache identity for a provider request. opencode's gateway uses
/// `affinity` for cache routing and `session_id` for the concrete session.
#[derive(Clone, Copy, Debug)]
pub struct ProviderSession<'a> {
    pub session_id: &'a str,
    pub affinity: &'a str,
    /// Agent-configured reasoning effort. `None` inherits the provider/model.
    pub reasoning_effort: Option<&'a str>,
    /// Per-request output cap (compaction `fitOutput`). `None` keeps the
    /// configured/provider default.
    pub max_tokens: Option<u64>,
    /// Upstream generation option `textVerbosity`, set by the verbosity
    /// plugin. Sent as top-level `verbosity` on the chat-completions
    /// protocol Stark speaks.
    pub text_verbosity: Option<&'a str>,
    /// Resolved upstream model `native` provider options (model + variant
    /// settings). Protocols consume the keys they type and pass the rest
    /// through the same way upstream `Protocol.withNative` does.
    pub native: Option<&'a Value>,
    /// Upstream `model.cache.ttl`, carried on provider requests as the
    /// request-level cache lifetime (`cache: { ttl }`). Protocol lowering
    /// attaches it to explicit cache markers (Anthropic `cache_control`,
    /// Bedrock `cachePoint`).
    pub cache_ttl: Option<&'a str>,
}

fn mime_extension(mime: &str) -> &'static str {
    match mime.to_ascii_lowercase().as_str() {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        _ => ".png",
    }
}

fn sniff_image_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47]) {
        "image/png"
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF8") {
        "image/gif"
    } else if bytes.len() >= 12 && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "image/png"
    }
}

fn models_url(base_url: &str) -> String {
    format!("{}/models", base_url.trim_end_matches('/'))
}

const FREEFORM_PREFIX: &str = "// @options:";

#[derive(Clone)]
struct FreeformField {
    name: String,
    schema: Value,
    required: bool,
}

/// OpenCode `OpenAIFreeform.resolve` for the one host tool that declares
/// freeform: `execute` with its required `code` string. Returns the custom
/// tool when the model advertises `text` (and `lark` when there are other
/// parameters).
fn freeform_execute(tool: &Value, formats: &[String]) -> Option<Value> {
    if !formats.iter().any(|format| format == "text") {
        return None;
    }
    let function = tool.get("function")?;
    if function.get("name")?.as_str()? != "execute" {
        return None;
    }
    let input = function.get("parameters")?;
    let properties = input.get("properties")?.as_object()?;
    let required = input
        .get("required")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !required.iter().any(|value| value.as_str() == Some("code"))
        || properties
            .get("code")
            .and_then(|schema| schema.get("type"))
            .and_then(Value::as_str)
            != Some("string")
    {
        return None;
    }
    let mut ordered: Vec<String> = ["timeout", "background"]
        .into_iter()
        .filter(|name| properties.contains_key(*name))
        .map(str::to_string)
        .collect();
    let extras: Vec<String> = properties
        .keys()
        .filter(|name| name.as_str() != "code" && !ordered.contains(name))
        .cloned()
        .collect();
    ordered.extend(extras);
    let fields: Vec<FreeformField> = ordered
        .into_iter()
        .filter_map(|name| {
            let schema = properties.get(&name)?.clone();
            Some(FreeformField {
                required: required
                    .iter()
                    .any(|value| value.as_str() == Some(name.as_str())),
                name,
                schema,
            })
        })
        .collect();
    let lark = formats.iter().any(|format| format == "lark");
    let description = function
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let description = if fields.is_empty() {
        description.to_string()
    } else {
        format!("{description}\n\n{}", freeform_options_description(&fields))
    };
    let format = if fields.is_empty() || !lark {
        json!({"type": "text"})
    } else {
        json!({
            "type": "grammar",
            "grammar": {"syntax": "lark", "definition": freeform_line_grammar(&fields)},
        })
    };
    Some(json!({
        "type": "custom",
        "custom": {
            "name": "execute",
            "description": description,
            "format": format,
        },
    }))
}

/// OpenCode `OpenAIFreeform.resolve` for Stark's two freeform tools:
/// `execute` (raw text, optional options line) and `apply_patch` (fixed Lark
/// grammar). Other tools keep their JSON function schema.
fn freeform_tools(
    tools: &[Value],
    formats: &[String],
) -> (
    Vec<Value>,
    std::collections::HashMap<String, FreeformCustom>,
) {
    if formats.is_empty() {
        return (tools.to_vec(), std::collections::HashMap::new());
    }
    let mut customs = std::collections::HashMap::new();
    let out = tools
        .iter()
        .map(|tool| {
            if let Some(custom) = freeform_execute(tool, formats) {
                customs.insert(
                    "execute".to_string(),
                    FreeformCustom {
                        field: "code".to_string(),
                        options: freeform_tool_has_options(tool),
                    },
                );
                return custom;
            }
            if let Some((custom, definition)) = freeform_patch(tool, formats) {
                let actual = tool
                    .get("function")
                    .and_then(|function| function.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("patch")
                    .to_string();
                customs.insert(actual, definition);
                return custom;
            }
            tool.clone()
        })
        .collect();
    (out, customs)
}

/// OpenCode `OpenAIFreeform.resolve` for the patch tool: a Lark-only freeform
/// with OpenCode's fixed grammar. Text-only models keep the JSON tool.
fn freeform_patch(tool: &Value, formats: &[String]) -> Option<(Value, FreeformCustom)> {
    if !formats.iter().any(|format| format == "lark") {
        return None;
    }
    let function = tool.get("function")?;
    let tool_name = function.get("name")?.as_str()?;
    if tool_name != "apply_patch" && tool_name != "patch" {
        return None;
    }
    let input = function.get("parameters")?;
    let properties = input.get("properties")?.as_object()?;
    if properties.len() != 1 {
        return None;
    }
    let (field, schema) = properties.iter().next()?;
    if schema.get("type").and_then(Value::as_str) != Some("string") {
        return None;
    }
    let required = input.get("required")?.as_array()?;
    if !required.iter().any(|value| value.as_str() == Some(field)) {
        return None;
    }
    let description = function
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let custom = json!({
        "type": "custom",
        "custom": {
            "name": tool_name,
            "description": description,
            "format": {
                "type": "grammar",
                "grammar": {"syntax": "lark", "definition": patch_grammar()},
            },
        },
    });
    Some((
        custom,
        FreeformCustom {
            field: field.clone(),
            options: false,
        },
    ))
}

/// OpenCode's fixed `packages/core/src/tool/patch-grammar.txt` (MIT).
///
/// Git may materialize the file with CRLF on Windows, but the grammar sent to
/// providers must be byte-identical across platforms.
fn patch_grammar() -> &'static str {
    static GRAMMAR: LazyLock<String> =
        LazyLock::new(|| include_str!("patch_grammar.lark").replace("\r\n", "\n"));
    GRAMMAR.as_str()
}

/// One declared custom tool: the required string field and whether the first
/// line carries the tool's other parameters (`// @options: {...}`).
#[derive(Clone, Debug)]
struct FreeformCustom {
    field: String,
    options: bool,
}

fn freeform_tool_has_options(tool: &Value) -> bool {
    tool.get("function")
        .and_then(|function| function.get("parameters"))
        .and_then(|parameters| parameters.get("properties"))
        .and_then(Value::as_object)
        .is_some_and(|properties| properties.keys().any(|name| name != "code"))
}

/// ECMAScript `Number::toString` for the values JSON carries. `JSON.stringify`
/// is what OpenCode uses to re-encode parsed tool input, so integral floats
/// lose their `.0` and exponent forms gain an explicit sign.
fn js_number(number: &serde_json::Number) -> String {
    if let Some(value) = number.as_i64() {
        return value.to_string();
    }
    if let Some(value) = number.as_u64() {
        return value.to_string();
    }
    let value = number.as_f64().unwrap_or(0.0);
    if value == 0.0 {
        return "0".to_string();
    }
    let abs = value.abs();
    if abs >= 1e21 || abs < 1e-6 {
        let formatted = format!("{value:e}");
        if let Some((mantissa, exponent)) = formatted.split_once('e') {
            let sign = if exponent.starts_with('-') { "" } else { "+" };
            return format!("{mantissa}e{sign}{exponent}");
        }
        return formatted;
    }
    if value.fract() == 0.0 {
        return format!("{value:.0}");
    }
    format!("{value}")
}

/// Compact JSON with JavaScript semantics (key order and number rendering),
/// matching OpenCode's `ProviderShared.encodeJson`.
pub fn js_json(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Number(number) => js_number(number),
        Value::String(text) => serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string()),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(js_json).collect::<Vec<_>>().join(",")
        ),
        Value::Object(object) => format!(
            "{{{}}}",
            object
                .iter()
                .map(|(key, value)| format!(
                    "{}:{}",
                    serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string()),
                    js_json(value)
                ))
                .collect::<Vec<_>>()
                .join(",")
        ),
    }
}

fn freeform_json(value: &Value) -> String {
    js_json(value)
}

fn freeform_lark_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

fn freeform_minimum(schema: &Value) -> i64 {
    let minimum = schema.get("minimum").and_then(Value::as_i64);
    let exclusive = schema
        .get("exclusiveMinimum")
        .and_then(Value::as_i64)
        .map(|value| value + 1);
    minimum
        .into_iter()
        .chain(exclusive)
        .max()
        .unwrap_or(i64::MIN)
}

fn freeform_value_rule(schema: &Value) -> Option<String> {
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        if values.is_empty() {
            return None;
        }
        return Some(format!(
            "({})",
            values
                .iter()
                .map(freeform_json)
                .collect::<Vec<_>>()
                .join(" | ")
        ));
    }
    match schema.get("type").and_then(Value::as_str) {
        Some("boolean") => Some("(\"true\" | \"false\")".to_string()),
        Some("number") => {
            Some("/-?(?:0|[1-9][0-9]*)(?:\\.[0-9]+)?(?:[eE][+-]?[0-9]+)?/".to_string())
        }
        Some("string") => Some(
            "/\"(?:[^\"\\\\\\x00-\\x1f]|\\\\[\"\\\\\\/bfnrt]|\\\\u[0-9a-fA-F]{4})*\"/".to_string(),
        ),
        Some("integer") => {
            let lowest = freeform_minimum(schema);
            if lowest >= 1 {
                Some("/[1-9][0-9]*/".to_string())
            } else if lowest >= 0 {
                Some("/0|[1-9][0-9]*/".to_string())
            } else {
                Some("/-?(?:0|[1-9][0-9]*)/".to_string())
            }
        }
        _ => None,
    }
}

fn freeform_sample(schema: &Value) -> Value {
    if let Some(value) = schema
        .get("enum")
        .and_then(Value::as_array)
        .and_then(|values| values.first())
    {
        return value.clone();
    }
    match schema.get("type").and_then(Value::as_str) {
        Some("boolean") => json!(true),
        Some("string") => json!("..."),
        _ => json!(freeform_minimum(schema).max(1)),
    }
}

fn freeform_options_description(fields: &[FreeformField]) -> String {
    let required: Vec<&FreeformField> = fields.iter().filter(|field| field.required).collect();
    let sample = if required.is_empty() {
        fields
            .iter()
            .find(|field| field.schema.get("type").and_then(Value::as_str) == Some("boolean"))
            .or_else(|| fields.first())
    } else {
        required.first().copied()
    };
    let example = sample
        .map(|field| {
            format!(
                "{}: {}",
                freeform_json(&Value::String(field.name.clone())),
                freeform_json(&freeform_sample(&field.schema))
            )
        })
        .unwrap_or_default();
    let mut out = vec![if required.is_empty() {
        "To set the parameters below, start with a `// @options:` line holding a JSON object of them, then write `code` from the next line. Leave the line out to use the defaults.".to_string()
    } else {
        "Start with a `// @options:` line holding a JSON object of the parameters below, then write `code` from the next line.".to_string()
    }];
    for field in fields {
        let kind = field
            .schema
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let description = field
            .schema
            .get("description")
            .and_then(Value::as_str)
            .map(|description| format!(": {description}"))
            .unwrap_or_default();
        out.push(format!(
            "- `{}` ({}{}){description}",
            field.name,
            kind,
            if field.required { ", required" } else { "" }
        ));
    }
    out.push("For example:".to_string());
    out.push(format!("{FREEFORM_PREFIX} {{{example}}}"));
    out.push("<code>".to_string());
    out.join("\n")
}

fn freeform_line_grammar(fields: &[FreeformField]) -> String {
    let rules: Vec<String> = fields
        .iter()
        .filter_map(|field| freeform_value_rule(&field.schema))
        .collect();
    if rules.len() != fields.len() {
        return String::new();
    }
    let has_required = fields.iter().any(|field| field.required);
    let pairs = fields
        .iter()
        .zip(rules.iter())
        .map(|(field, rule)| {
            format!(
                "{} \" \"* \":\" \" \"* {}",
                freeform_lark_string(&freeform_json(&Value::String(field.name.clone()))),
                rule
            )
        })
        .collect::<Vec<_>>()
        .join(" | ");
    [
        format!(
            "start: ff_line ff_body{}",
            if has_required { "" } else { " | ff_plain" }
        ),
        format!(
            "ff_line: {} \" \"* \"{{\" \" \"* ff_pair (\" \"* \",\" \" \"* ff_pair)* \" \"* \"}}\" \"\\n\"",
            freeform_lark_string(FREEFORM_PREFIX)
        ),
        format!("ff_pair: {pairs}"),
        "ff_body: /[\\s\\S]+/".to_string(),
        format!("ff_plain: /{}/", freeform_not_starting_with(FREEFORM_PREFIX)),
    ]
    .join("\n")
}

fn freeform_not_starting_with(prefix: &str) -> String {
    let chars: Vec<char> = prefix.chars().collect();
    let head = |end: usize| {
        chars[..end]
            .iter()
            .map(|character| freeform_escape_regex(&character.to_string()))
            .collect::<String>()
    };
    let differs = chars
        .iter()
        .enumerate()
        .map(|(index, character)| {
            format!(
                "{}[^{}]",
                head(index),
                freeform_escape_class(&character.to_string())
            )
        })
        .collect::<Vec<_>>();
    let shorter = (0..chars.len().saturating_sub(1))
        .map(|index| head(index + 1))
        .collect::<Vec<_>>();
    format!(
        "(?:{})[\\s\\S]*{}",
        differs.join("|"),
        if shorter.is_empty() {
            String::new()
        } else {
            format!("|{}", shorter.join("|"))
        }
    )
}

fn freeform_escape_regex(text: &str) -> String {
    text.chars()
        .map(|character| {
            if matches!(
                character,
                '\\' | '^'
                    | '$'
                    | '.'
                    | '*'
                    | '+'
                    | '?'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '|'
                    | '/'
            ) {
                format!("\\{character}")
            } else {
                character.to_string()
            }
        })
        .collect()
}

fn freeform_escape_class(text: &str) -> String {
    text.chars()
        .map(|character| {
            if matches!(character, '\\' | ']' | '^' | '-' | '/') {
                format!("\\{character}")
            } else {
                character.to_string()
            }
        })
        .collect()
}

/// OpenCode `OpenAIFreeform.parse`: the raw call text becomes JSON arguments
/// for the tool's field, and a valid first-line options object is returned as
/// the replay header. Malformed options text stays raw, exactly like OpenCode,
/// so downstream JSON parsing rejects the call instead of running the line.
fn freeform_parse(raw: &str, options: bool, field: &str) -> (String, Option<String>) {
    let plain = || (js_json(&json!({ field: raw })), None);
    if !options {
        return plain();
    }
    let Some(end) = raw.find('\n') else {
        return plain();
    };
    let header = &raw[..end];
    let Some(options_text) = header.strip_prefix(FREEFORM_PREFIX) else {
        return plain();
    };
    let Ok(Value::Object(mut object)) = serde_json::from_str::<Value>(options_text) else {
        return (raw.to_string(), None);
    };
    object.insert(field.to_string(), Value::String(raw[end + 1..].to_string()));
    (js_json(&Value::Object(object)), Some(header.to_string()))
}

fn freeform_options(object: &serde_json::Map<String, Value>) -> Option<String> {
    let mut options = Vec::new();
    for name in ["timeout", "background"] {
        if let Some(value) = object.get(name) {
            options.push(format!(
                "{}:{}",
                freeform_json(&Value::String(name.to_string())),
                freeform_json(value)
            ));
        }
    }
    (!options.is_empty()).then(|| options.join(","))
}

fn freeform_header_matches(header: &str, input: &Value) -> bool {
    let Some(saved) = header
        .strip_prefix(FREEFORM_PREFIX)
        .and_then(|value| serde_json::from_str::<Value>(value.trim()).ok())
        .and_then(|value| value.as_object().cloned())
    else {
        return false;
    };
    let Some(object) = input.as_object() else {
        return false;
    };
    ["timeout", "background"]
        .iter()
        .all(|name| saved.get(*name) == object.get(*name))
}

fn freeform_raw(input: &Value, header: Option<&str>, custom: &FreeformCustom) -> String {
    let Some(object) = input.as_object() else {
        return freeform_json(input);
    };
    let Some(value) = object.get(&custom.field).and_then(Value::as_str) else {
        return freeform_json(input);
    };
    if !custom.options {
        return value.to_string();
    }
    let Some(options) = freeform_options(object) else {
        return value.to_string();
    };
    if let Some(header) = header
        && freeform_header_matches(header, input)
    {
        return format!("{header}\n{value}");
    }
    format!("{FREEFORM_PREFIX} {{{options}}}\n{value}")
}

fn openai_chat_invalid_request(message: impl Into<String>) -> ProviderError {
    ProviderError::HttpStatus {
        status: 400,
        body: message.into(),
        retry_after: None,
        retryable: None,
    }
}

fn openai_chat_inline_required() -> ProviderError {
    openai_chat_invalid_request(
        "OpenAI Chat requires inline media (bytes or base64); url sources must be materialized first",
    )
}

fn openai_chat_audio_format(mime: &str) -> String {
    let lower = mime.to_ascii_lowercase();
    let subtype = lower.strip_prefix("audio/").unwrap_or(&lower);
    let subtype = subtype.split(';').next().unwrap_or_default().trim();
    let subtype = subtype.strip_prefix("x-").unwrap_or(subtype);
    match subtype {
        "mpeg" => "mp3".to_string(),
        "wave" | "vnd.wave" => "wav".to_string(),
        _ => subtype.to_string(),
    }
}

/// Upstream OpenAI Chat `lowerMedia`: audio uses `input_audio` with base64
/// payload and format name, PDFs use inline `file` parts, image/video URLs use
/// `image_url`/`video_url`, and other media types are rejected.
fn lower_openai_chat_media(image: &ImagePart) -> Result<Value, ProviderError> {
    let mime = crate::image_effective_mime(image)
        .filter(|mime| !mime.trim().is_empty())
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let lower = mime.to_ascii_lowercase();
    if lower.starts_with("audio/") {
        let Some((inline_mime, data)) = crate::image_inline_parts(image) else {
            return Err(openai_chat_inline_required());
        };
        return Ok(json!({
            "type": "input_audio",
            "input_audio": {
                "data": data,
                "format": openai_chat_audio_format(&inline_mime),
            },
        }));
    }
    if lower == "application/pdf" {
        let Some((inline_mime, data)) = crate::image_inline_parts(image) else {
            return Err(openai_chat_inline_required());
        };
        let filename = if image.note.is_empty() {
            "document.pdf"
        } else {
            image.note.as_str()
        };
        return Ok(json!({
            "type": "file",
            "file": {
                "filename": filename,
                "file_data": crate::normalized_data_url(&inline_mime, &data),
            },
        }));
    }
    let is_image = lower.starts_with("image/");
    let is_video = lower.starts_with("video/");
    if !is_image && !is_video {
        return Err(openai_chat_invalid_request(format!(
            "OpenAI Chat does not support media type {mime}"
        )));
    }
    let url = if let Some(url) = crate::image_remote_url(image) {
        url
    } else if let Some((inline_mime, data)) = crate::image_inline_parts(image) {
        crate::normalized_data_url(&inline_mime, &data)
    } else {
        return Err(openai_chat_inline_required());
    };
    if is_video {
        Ok(json!({"type": "video_url", "video_url": {"url": url}}))
    } else {
        Ok(json!({"type": "image_url", "image_url": {"url": url}}))
    }
}

fn lower_openai_chat_messages(messages: &[ChatMessage]) -> Result<Value, ProviderError> {
    let mut value = serde_json::to_value(messages).map_err(ProviderError::from)?;
    let Some(items) = value.as_array_mut() else {
        return Ok(value);
    };
    for (item, original) in items.iter_mut().zip(messages) {
        if original.images.is_empty() {
            continue;
        }
        let Some(content) = item.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        let mut images = original.images.iter();
        for part in content.iter_mut() {
            if part.get("type").and_then(Value::as_str) != Some("image_url") {
                continue;
            }
            let Some(image) = images.next() else {
                break;
            };
            *part = lower_openai_chat_media(image)?;
        }
    }
    Ok(value)
}

fn freeform_messages(
    messages: &[ChatMessage],
    customs: &std::collections::HashMap<String, FreeformCustom>,
) -> Result<Value, ProviderError> {
    let mut value = lower_openai_chat_messages(messages)?;
    let Some(items) = value.as_array_mut() else {
        return Ok(value);
    };
    for message in items {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) else {
            continue;
        };
        for call in calls.iter_mut() {
            let name = call
                .get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let Some(custom) = name.as_deref().and_then(|name| customs.get(name)) else {
                if let Some(object) = call.as_object_mut() {
                    object.remove("custom_header");
                }
                continue;
            };
            let Some(arguments) = call
                .get("function")
                .and_then(|function| function.get("arguments"))
                .and_then(Value::as_str)
            else {
                if let Some(object) = call.as_object_mut() {
                    object.remove("custom_header");
                }
                continue;
            };
            let Ok(input) = serde_json::from_str::<Value>(arguments) else {
                if let Some(object) = call.as_object_mut() {
                    object.remove("custom_header");
                }
                continue;
            };
            let id = call.get("id").cloned().unwrap_or(Value::Null);
            let header = call
                .get("custom_header")
                .and_then(Value::as_str)
                .map(str::to_string);
            *call = json!({
                "id": id,
                "type": "custom",
                "custom": {
                    "name": name,
                    "input": freeform_raw(&input, header.as_deref(), custom),
                },
            });
        }
    }
    Ok(value)
}

/// OpenCode's OpenAI Chat lowering for chronological `Message.system(...)`
/// updates: XML-escape the text, wrap it in `<system-update>`, and merge it
/// into the preceding user message when one is last, exactly like
/// `ProviderShared.wrappedSystemUpdate` + `lowerMessages`.
fn wrap_system_update(text: &str) -> String {
    let escaped = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!("<system-update>\n{escaped}\n</system-update>")
}

/// OpenCode re-encodes a replayed function call from its parsed input
/// (`encodeJson(part.input)`), which drops insignificant whitespace, normalizes
/// escapes/numbers, and keeps key order. Malformed arguments never became a
/// tool call upstream, so they are left untouched.
fn normalize_function_arguments(value: &mut Value) {
    let Some(messages) = value.as_array_mut() else {
        return;
    };
    for message in messages {
        let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) else {
            continue;
        };
        for call in calls {
            if call.get("type").and_then(Value::as_str) != Some("function") {
                continue;
            }
            let Some(constructed) = call.get("function") else {
                continue;
            };
            let Some(arguments) = constructed.get("arguments").and_then(Value::as_str) else {
                continue;
            };
            let Ok(parsed) = serde_json::from_str::<Value>(arguments) else {
                continue;
            };
            if let Some(function) = call.get_mut("function") {
                function["arguments"] = Value::String(js_json(&parsed));
            }
        }
    }
}

fn lower_system_updates(value: &mut Value) {
    lower_system_updates_with_cache(value, &[], None, None);
}

fn lower_system_updates_with_cache(
    value: &mut Value,
    original: &[ChatMessage],
    plan: Option<&cache::CachePlan>,
    ttl: Option<&str>,
) {
    let Some(messages) = value.as_array_mut() else {
        return;
    };
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    for (index, message) in std::mem::take(messages).into_iter().enumerate() {
        if index > 0 && message.get("role").and_then(Value::as_str) == Some("system") {
            let wrapped = wrap_system_update(
                message
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            );
            let apply_cache = plan.is_some_and(|plan| {
                plan.message(index) == cache::MessageMark::Text
                    && original
                        .get(index)
                        .is_some_and(|message| message.role == "system")
            });
            if let Some(previous) = out.last_mut()
                && previous.get("role").and_then(Value::as_str) == Some("user")
            {
                match previous.get_mut("content") {
                    Some(Value::String(content)) => {
                        if apply_cache {
                            let previous_text = content.clone();
                            previous["content"] = json!([
                                {"type": "text", "text": previous_text},
                                {
                                    "type": "text",
                                    "text": wrapped,
                                    "cache_control": cache_control_marker(ttl),
                                },
                            ]);
                        } else {
                            content.push('\n');
                            content.push_str(&wrapped);
                        }
                        continue;
                    }
                    Some(Value::Array(parts)) => {
                        let mut part = json!({"type": "text", "text": wrapped});
                        if apply_cache {
                            part["cache_control"] = cache_control_marker(ttl);
                        }
                        parts.push(part);
                        continue;
                    }
                    _ => {}
                }
            }
            if apply_cache {
                out.push(json!({
                    "role": "user",
                    "content": [{
                        "type": "text",
                        "text": wrapped,
                        "cache_control": cache_control_marker(ttl),
                    }],
                }));
            } else {
                out.push(json!({"role": "user", "content": wrapped}));
            }
            continue;
        }
        out.push(message);
    }
    *messages = out;
}

fn freeform_strip_headers(value: &mut Value) {
    let Some(items) = value.as_array_mut() else {
        return;
    };
    for message in items {
        let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) else {
            continue;
        };
        for call in calls {
            if let Some(object) = call.as_object_mut() {
                object.remove("custom_header");
            }
        }
    }
}

fn freeform_stream_delta(raw: &str) -> String {
    let encoded = serde_json::to_string(raw).unwrap_or_else(|_| "\"\"".to_string());
    encoded[1..encoded.len().saturating_sub(1)].to_string()
}

fn freeform_stream_start(field: &str, raw: &str) -> String {
    format!(
        "{{{}:\"{}",
        js_json(&Value::String(field.to_string())),
        freeform_stream_delta(raw)
    )
}

fn freeform_stream_close() -> &'static str {
    "\"}"
}

fn freeform_stream(
    stream: EventStream,
    customs: std::collections::HashMap<String, FreeformCustom>,
) -> EventStream {
    let out = async_stream::try_stream! {
        let mut stream = stream;
        let mut order: Vec<usize> = Vec::new();
        let mut pending: std::collections::BTreeMap<
            usize,
            (Option<String>, Option<String>, String, bool),
        > = std::collections::BTreeMap::new();
        while let Some(event) = stream.next().await {
            match event? {
                ProviderEvent::CustomTool {
                    index,
                    id,
                    name,
                    input,
                } => {
                    let entry = pending.entry(index).or_insert_with(|| {
                        order.push(index);
                        (None, None, String::new(), false)
                    });
                    if id.is_some() {
                        entry.0 = id.clone();
                    }
                    if name.is_some() {
                        entry.1 = name.clone();
                    }
                    let chunk = input.unwrap_or_default();
                    entry.2.push_str(&chunk);
                    let first = !entry.3;
                    entry.3 = true;
                    let field = entry
                        .1
                        .as_deref()
                        .and_then(|name| customs.get(name))
                        .map(|custom| custom.field.as_str())
                        .unwrap_or("input");
                    let arguments = if first {
                        freeform_stream_start(field, &chunk)
                    } else {
                        freeform_stream_delta(&chunk)
                    };
                    yield ProviderEvent::ToolCall {
                        index,
                        id,
                        name,
                        arguments: Some(arguments),
                        provider_executed: false,
                    };
                }
                ProviderEvent::Done { finish_reason } => {
                    for index in order.drain(..) {
                        if let Some((id, name, raw, _opened)) = pending.remove(&index) {
                            yield ProviderEvent::ToolCall {
                                index,
                                id: None,
                                name: None,
                                arguments: Some(freeform_stream_close().to_string()),
                                provider_executed: false,
                            };
                            let custom = name.as_deref().and_then(|name| customs.get(name));
                            let (arguments, header) = match custom {
                                Some(custom) => {
                                    freeform_parse(&raw, custom.options, &custom.field)
                                }
                                None => freeform_parse(&raw, false, "input"),
                            };
                            yield ProviderEvent::ToolCallFinal {
                                index,
                                id,
                                name,
                                arguments,
                                header,
                                provider_executed: false,
                            };
                        }
                    }
                    yield ProviderEvent::Done { finish_reason };
                }
                other => yield other,
            }
        }
    };
    Box::pin(out)
}

fn is_azure_responses(config: &ProviderConfig) -> bool {
    let mode = config.mode.to_ascii_lowercase();
    if mode.contains("azure") {
        return true;
    }
    let base = config.base_url.to_ascii_lowercase();
    base.contains(".openai.azure.com")
        || base.contains(".cognitiveservices.azure.com")
        || base.contains(".services.ai.azure.com")
}

fn openai_chat_supports_store(config: &ProviderConfig) -> bool {
    let mode = config.mode.to_ascii_lowercase();
    let base = config.base_url.to_ascii_lowercase();
    matches!(mode.as_str(), "openai" | "azure")
        || base.contains("api.openai.com")
        || base.contains(".openai.azure.com")
        || base.contains(".cognitiveservices.azure.com")
        || base.contains(".services.ai.azure.com")
}

fn openai_chat_affinity_capability(config: &ProviderConfig) -> bool {
    matches!(
        config.mode.to_ascii_lowercase().as_str(),
        "openai"
            | "azure"
            | "cerebras"
            | "deepinfra"
            | "digitalocean"
            | "fireworks"
            | "meta"
            | "moonshot"
            | "moonshotai"
            | "openrouter"
    )
}

fn openai_chat_cache_targets(config: &ProviderConfig) -> Option<cache::CacheTargets> {
    match config.mode.to_ascii_lowercase().as_str() {
        "digitalocean" => Some(cache::CacheTargets::ALL),
        "openrouter" | "vercel-ai-gateway" => {
            let id = config.model.trim_start_matches('~');
            if id.starts_with("anthropic/") {
                Some(cache::CacheTargets::ALL)
            } else if id.starts_with("qwen/") || id.starts_with("alibaba/qwen") {
                Some(cache::CacheTargets::SYSTEM_AND_MESSAGES)
            } else {
                None
            }
        }
        "alibaba" => config
            .model
            .to_ascii_lowercase()
            .starts_with("qwen")
            .then_some(cache::CacheTargets::SYSTEM_AND_MESSAGES),
        _ => None,
    }
}

fn openai_chat_metadata(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let mut metadata = Map::new();
    for (key, value) in object {
        metadata.insert(key.clone(), json!(value.as_str()?));
    }
    Some(Value::Object(metadata))
}

fn cache_control_marker(ttl: Option<&str>) -> Value {
    match ttl {
        Some(ttl) => json!({"type": "ephemeral", "ttl": ttl}),
        None => json!({"type": "ephemeral"}),
    }
}

fn mark_chat_text_content(message: &mut Value, ttl: Option<&str>) {
    let Some(object) = message.as_object_mut() else {
        return;
    };
    let marker = cache_control_marker(ttl);
    match object.get_mut("content") {
        Some(Value::String(text)) => {
            let text = text.clone();
            object.insert(
                "content".to_string(),
                json!([{"type": "text", "text": text, "cache_control": marker}]),
            );
        }
        Some(Value::Array(parts)) => {
            if let Some(Value::Object(part)) = parts
                .iter_mut()
                .rev()
                .find(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            {
                part.insert("cache_control".to_string(), marker);
            }
        }
        _ => {}
    }
}

fn apply_openai_chat_message_markers(
    messages: &mut Value,
    original: &[ChatMessage],
    plan: &cache::CachePlan,
    ttl: Option<&str>,
) {
    let Some(items) = messages.as_array_mut() else {
        return;
    };
    for (index, message) in items.iter_mut().enumerate() {
        let Some(original_message) = original.get(index) else {
            continue;
        };
        if original_message.role == "system" {
            if index == 0 && plan.system.first().copied().unwrap_or(false) {
                mark_chat_text_content(message, ttl);
            }
            continue;
        }
        match plan.message(index) {
            cache::MessageMark::Text
                if matches!(original_message.role.as_str(), "user" | "assistant") =>
            {
                mark_chat_text_content(message, ttl);
            }
            cache::MessageMark::Tool if original_message.role == "tool" => {
                mark_chat_text_content(message, ttl);
            }
            _ => {}
        }
    }
}

fn apply_openai_chat_cache_markers(
    messages: &mut Value,
    tools: &mut [Value],
    original: &[ChatMessage],
    config: &ProviderConfig,
    session: Option<ProviderSession<'_>>,
) {
    let Some(targets) = openai_chat_cache_targets(config) else {
        lower_system_updates(messages);
        return;
    };
    let setting = cache::CacheSetting::from_ttl(session.and_then(|session| session.cache_ttl));
    let plan = cache::build_plan_with_targets(&setting, original, tools.len(), targets);
    let ttl = setting.resolve().ttl;
    apply_openai_chat_message_markers(messages, original, &plan, ttl.as_deref());
    if plan.tools
        && let Some(last) = tools.last_mut()
        && let Some(object) = last.as_object_mut()
    {
        object.insert(
            "cache_control".to_string(),
            cache_control_marker(ttl.as_deref()),
        );
    }
    lower_system_updates_with_cache(messages, original, Some(&plan), ttl.as_deref());
}

fn apply_openai_chat_options(
    body: &mut Value,
    config: &ProviderConfig,
    has_tools: bool,
    session: Option<ProviderSession<'_>>,
) -> Result<(), ProviderError> {
    let native = session
        .and_then(|session| session.native)
        .and_then(Value::as_object);
    let cache_setting =
        cache::CacheSetting::from_ttl(session.and_then(|session| session.cache_ttl));
    let policy = cache::validate(&cache_setting, "OpenAI Chat").map_err(|message| {
        ProviderError::HttpStatus {
            status: 400,
            body: message,
            retry_after: None,
            retryable: None,
        }
    })?;

    if openai_chat_supports_store(config) {
        let store = native
            .and_then(|native| native.get("store"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        body["store"] = json!(store);
    }

    if openai_chat_affinity_capability(config)
        && !matches!(cache_setting, cache::CacheSetting::None)
        && let Some(session) = session
        && !session.affinity.is_empty()
    {
        let key: String = session.affinity.chars().take(64).collect();
        body["prompt_cache_key"] = json!(key);
    }
    // Inline markers carry the lifetime when the policy places them; requests
    // on routes without explicit marker support use the request-level TTL.
    if openai_chat_cache_targets(config).is_none()
        && let Some(ttl) = policy.ttl.as_deref()
    {
        if ttl == "24h" {
            body["prompt_cache_retention"] = json!(ttl);
        } else {
            body["prompt_cache_options"] = json!({"ttl": ttl});
        }
    }

    let native_effort = native
        .and_then(|native| native.get("reasoningEffort"))
        .and_then(Value::as_str)
        .filter(|effort| !effort.is_empty())
        .map(str::to_string);
    let effort = native_effort.or_else(|| {
        session
            .and_then(|session| session.reasoning_effort)
            .and_then(normalize_reasoning_effort)
            .map(str::to_string)
    });
    if let Some(effort) = effort {
        if config.mode == "openrouter" {
            body["reasoning"] = json!({"effort": effort});
        } else {
            body["reasoning_effort"] = json!(effort);
        }
    }

    let verbosity = native
        .and_then(|native| native.get("textVerbosity"))
        .and_then(Value::as_str)
        .filter(|verbosity| !verbosity.is_empty())
        .map(str::to_string)
        .or_else(|| {
            session
                .and_then(|session| session.text_verbosity)
                .filter(|verbosity| !verbosity.is_empty())
                .map(str::to_string)
        });
    if let Some(verbosity) = verbosity {
        body["verbosity"] = json!(verbosity);
    }

    if let Some(service_tier) = native
        .and_then(|native| native.get("serviceTier"))
        .and_then(Value::as_str)
        .filter(|tier| !tier.is_empty())
    {
        body["service_tier"] = json!(service_tier);
    }

    if has_tools
        && let Some(parallel) = native
            .and_then(|native| native.get("parallelToolCalls"))
            .and_then(Value::as_bool)
    {
        body["parallel_tool_calls"] = json!(parallel);
    }

    if let Some(metadata) = native
        .and_then(|native| native.get("metadata"))
        .and_then(openai_chat_metadata)
    {
        body["metadata"] = metadata;
    }
    if let Some(safety_identifier) = native
        .and_then(|native| native.get("safetyIdentifier"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        body["safety_identifier"] = json!(safety_identifier);
    }
    for (native_key, body_key) in [
        ("topP", "top_p"),
        ("frequencyPenalty", "frequency_penalty"),
        ("presencePenalty", "presence_penalty"),
    ] {
        if let Some(value) = native
            .and_then(|native| native.get(native_key))
            .and_then(Value::as_f64)
        {
            body[body_key] = json!(value);
        }
    }
    if let Some(seed) = native
        .and_then(|native| native.get("seed"))
        .and_then(Value::as_i64)
    {
        body["seed"] = json!(seed);
    }
    if let Some(stop) = native
        .and_then(|native| native.get("stop"))
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty() && items.iter().all(Value::is_string))
    {
        body["stop"] = Value::Array(stop.clone());
    }
    if has_tools && let Some(choice) = native.and_then(|native| native.get("toolChoice")) {
        let choice = match crate::parse_tool_choice(choice)? {
            crate::ToolChoice::Auto { .. } => json!("auto"),
            crate::ToolChoice::None { .. } => json!("none"),
            crate::ToolChoice::Required { .. } => json!("required"),
            crate::ToolChoice::Tool { name, .. } => {
                json!({"type": "function", "function": {"name": name}})
            }
        };
        body["tool_choice"] = choice;
    }

    Ok(())
}

impl Provider {
    /// Fetch model metadata (context window) from the OpenAI-compatible
    /// `/models` endpoint and cache it for compaction. Best-effort: failures
    /// leave the conservative default in place.
    pub async fn refresh_model_contexts(&self) -> Result<usize, ProviderError> {
        let url = models_url(&self.config.base_url);
        let mut request = self
            .client
            .get(url)
            .timeout(std::time::Duration::from_secs(15));
        request = if self.protocol.is_anthropic() {
            request
                .header("x-api-key", &self.config.api_key)
                .header("anthropic-version", anthropic::VERSION)
        } else if self.protocol == ProviderProtocol::Gemini {
            request.header("x-goog-api-key", &self.config.api_key)
        } else {
            request.bearer_auth(&self.config.api_key)
        };
        let response = request.send().await?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(ProviderError::HttpStatus {
                status,
                body: format!("HTTP {status}: {}", gateway_message(&body)),
                retry_after: None,
                retryable: None,
            });
        }
        let value: Value = response.json().await?;
        let windows = parse_model_windows(&value);
        for (id, window) in &windows {
            remember_context_window(id, *window);
        }
        Ok(windows.len())
    }

    pub fn new(config: ProviderConfig) -> Result<Self, ProviderError> {
        let client = reqwest::Client::builder()
            .user_agent("stark-rs/0.1")
            // Fail fast instead of hanging on a dead network, and cap a single
            // request so a stalled stream surfaces as an error, not silence.
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(1_800))
            .build()?;
        Ok(Self {
            client,
            config,
            protocol: ProviderProtocol::OpenAiChat,
            fallback: None,
            fallback_protocol: ProviderProtocol::OpenAiChat,
            freeform: Vec::new(),
        })
    }

    /// Attach a second provider used when the primary handshake fails or its
    /// circuit breaker is open.
    pub fn with_fallback(mut self, fallback: ProviderConfig) -> Self {
        self.fallback = Some(fallback);
        self.fallback_protocol = ProviderProtocol::OpenAiChat;
        self
    }

    /// Attach a fallback provider together with its wire protocol.
    pub fn with_fallback_protocol(
        mut self,
        fallback: ProviderConfig,
        protocol: ProviderProtocol,
    ) -> Self {
        self.fallback = Some(fallback);
        self.fallback_protocol = protocol;
        self
    }

    /// Select the provider wire protocol. Defaults to OpenAI Chat Completions.
    pub fn with_protocol(mut self, protocol: ProviderProtocol) -> Self {
        self.protocol = protocol;
        self
    }

    pub fn protocol(&self) -> ProviderProtocol {
        self.protocol
    }

    pub fn metadata_key(&self) -> String {
        metadata_key(self.protocol, &self.config)
    }

    /// OpenCode model capability: freeform tool formats (`text`, `lark`,
    /// `regex`). An empty list keeps the JSON function schema.
    pub fn with_freeform(mut self, formats: Vec<String>) -> Self {
        self.freeform = formats
            .into_iter()
            .map(|format| format.trim().to_ascii_lowercase())
            .filter(|format| matches!(format.as_str(), "text" | "lark" | "regex"))
            .collect();
        self
    }

    pub fn fallback(&self) -> Option<&ProviderConfig> {
        self.fallback.as_ref()
    }

    pub fn config(&self) -> &ProviderConfig {
        &self.config
    }

    /// Clone this provider with a different model. Used by background memory
    /// work so extraction/consolidation can run on a cheaper model without
    /// changing the foreground agent's model.
    pub fn with_model(&self, model: &str) -> Result<Self, ProviderError> {
        let model = model.trim();
        if model.is_empty() {
            return Ok(self.clone());
        }
        let mut config = self.config.clone();
        config.model = self.config.resolve_model(model);
        let mut provider = Self::new(config)?;
        provider.protocol = self.protocol;
        provider.fallback = self.fallback.clone();
        provider.fallback_protocol = self.fallback_protocol;
        if provider
            .config
            .model
            .eq_ignore_ascii_case(&self.config.model)
        {
            provider.freeform = self.freeform.clone();
        }
        Ok(provider)
    }

    /// Collect a non-tool stream into one text result. Memory extraction and
    /// consolidation never call tools, so a plain helper keeps those paths
    /// small and testable.
    fn generate_endpoint(&self, suffix: &str) -> String {
        format!("{}/{suffix}", self.config.base_url.trim_end_matches('/'))
    }

    fn generate_request(&self, url: &str) -> reqwest::RequestBuilder {
        let mut request = self.client.post(url);
        if !self.config.api_key.trim().is_empty() {
            request = request.bearer_auth(&self.config.api_key);
        }
        request
    }

    async fn generate_response_json(
        &self,
        response: reqwest::Response,
    ) -> Result<Value, ProviderError> {
        let status = response.status().as_u16();
        let body_text = response.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            return Err(ProviderError::HttpStatus {
                status,
                body: body_text.chars().take(2000).collect(),
                retry_after: None,
                retryable: None,
            });
        }
        serde_json::from_str(&body_text)
            .map_err(|error| ProviderError::Transport(format!("invalid provider JSON: {error}")))
    }

    /// Image generation/edit over the OpenAI-compatible images API
    /// (`/images/generations` text-only, `/images/edits` multipart
    /// with reference images). URLs in responses are downloaded so
    /// callers always get inline bytes.
    pub async fn generate_image_for(
        &self,
        model: &str,
        prompt: &str,
        images: &[(Vec<u8>, String, String)],
        n: u32,
        size: Option<&str>,
    ) -> Result<Vec<(Vec<u8>, String)>, ProviderError> {
        use base64::Engine as _;
        let response = if images.is_empty() {
            let mut body = json!({
                "model": model,
                "prompt": prompt,
                "n": n.max(1),
                "response_format": "b64_json",
            });
            if let Some(size) = size {
                body["size"] = json!(size);
            }
            self.generate_request(&self.generate_endpoint("images/generations"))
                .json(&body)
                .send()
                .await
                .map_err(ProviderError::from)?
        } else {
            let mut form = reqwest::multipart::Form::new()
                .text("model", model.to_string())
                .text("prompt", prompt.to_string())
                .text("n", n.max(1).to_string());
            if let Some(size) = size {
                form = form.text("size", size.to_string());
            }
            for (bytes, mime, name) in images {
                let part = reqwest::multipart::Part::bytes(bytes.clone())
                    .file_name(if name.is_empty() {
                        format!("image{}", mime_extension(mime))
                    } else {
                        name.clone()
                    })
                    .mime_str(mime)
                    .map_err(|error| ProviderError::Transport(error.to_string()))?;
                form = form.part("image", part);
            }
            self.generate_request(&self.generate_endpoint("images/edits"))
                .multipart(form)
                .send()
                .await
                .map_err(ProviderError::from)?
        };
        let value = self.generate_response_json(response).await?;
        let Some(data) = value.get("data").and_then(Value::as_array) else {
            return Err(ProviderError::Transport(
                "image provider response has no data array".to_string(),
            ));
        };
        let mut out: Vec<(Vec<u8>, String)> = Vec::new();
        for item in data {
            if let Some(b64) = item.get("b64_json").and_then(Value::as_str) {
                let compact: String = b64.chars().filter(|c| !c.is_whitespace()).collect();
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(&compact)
                    .map_err(|error| ProviderError::Transport(error.to_string()))?;
                let mime = sniff_image_mime(&bytes).to_string();
                out.push((bytes, mime));
            } else if let Some(url) = item.get("url").and_then(Value::as_str) {
                let bytes = self
                    .client
                    .get(url)
                    .send()
                    .await
                    .map_err(ProviderError::from)?
                    .bytes()
                    .await
                    .map_err(ProviderError::from)?
                    .to_vec();
                let mime = sniff_image_mime(&bytes).to_string();
                out.push((bytes, mime));
            }
        }
        if out.is_empty() {
            return Err(ProviderError::Transport(
                "image provider returned no images".to_string(),
            ));
        }
        Ok(out)
    }

    /// Speech-to-text over the OpenAI-compatible audio API
    /// (`/audio/transcriptions`, multipart file upload).
    #[allow(clippy::too_many_arguments)]
    pub async fn transcribe_for(
        &self,
        model: &str,
        audio: &[u8],
        filename: &str,
        mime: &str,
        language: Option<&str>,
        prompt: Option<&str>,
        timestamps: Option<&str>,
    ) -> Result<TranscriptionOutput, ProviderError> {
        let part = reqwest::multipart::Part::bytes(audio.to_vec())
            .file_name(filename.to_string())
            .mime_str(mime)
            .map_err(|error| ProviderError::Transport(error.to_string()))?;
        let mut form = reqwest::multipart::Form::new()
            .part("file", part)
            .text("model", model.to_string());
        if let Some(language) = language.filter(|value| !value.is_empty()) {
            form = form.text("language", language.to_string());
        }
        if let Some(prompt) = prompt.filter(|value| !value.is_empty()) {
            form = form.text("prompt", prompt.to_string());
        }
        if let Some(timestamps) = timestamps {
            form = form
                .text("response_format", "verbose_json")
                .text("timestamp_granularities[]", timestamps.to_string());
        }
        let response = self
            .generate_request(&self.generate_endpoint("audio/transcriptions"))
            .multipart(form)
            .send()
            .await
            .map_err(ProviderError::from)?;
        let value = self.generate_response_json(response).await?;
        let text = value
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let language = value
            .get("language")
            .and_then(Value::as_str)
            .map(|language| language.to_lowercase());
        let duration = value.get("duration").and_then(Value::as_f64);
        let timing_list = |key: &str, word: bool| -> Option<Vec<TranscriptionTiming>> {
            let items = value.get(key).and_then(Value::as_array)?;
            let mapped: Vec<TranscriptionTiming> = items
                .iter()
                .filter_map(|item| {
                    let text = if word {
                        item.get("word")
                            .or_else(|| item.get("text"))
                            .and_then(Value::as_str)?
                    } else {
                        item.get("text").and_then(Value::as_str)?
                    };
                    let start = item.get("start").and_then(Value::as_f64)?;
                    let end = item.get("end").and_then(Value::as_f64)?;
                    Some(TranscriptionTiming {
                        text: text.trim().to_string(),
                        start_seconds: start,
                        end_seconds: end,
                    })
                })
                .collect();
            (!mapped.is_empty()).then_some(mapped)
        };
        Ok(TranscriptionOutput {
            text,
            language,
            duration,
            segments: timing_list("segments", false),
            words: timing_list("words", true),
        })
    }

    /// Text-to-speech over the OpenAI-compatible audio API
    /// (`/audio/speech`): posts the prepared request body and returns
    /// the raw audio bytes. Callers build the body (model resolution
    /// and request mapping live in `stark-core::generate`).
    pub async fn speech_for(&self, body: &Value) -> Result<Vec<u8>, ProviderError> {
        let response = self
            .generate_request(&self.generate_endpoint("audio/speech"))
            .json(body)
            .send()
            .await
            .map_err(ProviderError::from)?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            let body_text = response.text().await.unwrap_or_default();
            return Err(ProviderError::HttpStatus {
                status,
                body: body_text.chars().take(2000).collect(),
                retry_after: None,
                retryable: None,
            });
        }
        Ok(response
            .bytes()
            .await
            .map_err(ProviderError::from)?
            .to_vec())
    }

    /// Whether this route supports explicit (endpoint or in-band trigger)
    /// native compaction (upstream `ai.canCompact`).
    pub fn supports_compaction_endpoint(&self) -> bool {
        self.protocol == ProviderProtocol::OpenAiResponses
    }

    /// Whether this route supports a `compaction_trigger` checkpoint request
    /// (OpenAI Responses only; Azure, xAI and compatible Responses routes do
    /// not inherit the trigger).
    pub fn supports_compaction_trigger(&self) -> bool {
        self.protocol == ProviderProtocol::OpenAiResponses
            && !responses::is_xai_responses(&self.config)
            && !is_azure_responses(&self.config)
    }

    fn responses_body_for_compaction(
        &self,
        messages: &[ChatMessage],
        tools: &[Value],
        temperature: f64,
        session: ProviderSession<'_>,
    ) -> Result<Value, ProviderError> {
        let projected = stark_contract::model_tool::project_specs(tools, &self.config.model);
        let (lowered_tools, customs) = responses::lower_tools(&projected, &self.freeform);
        responses::build_body(&responses::RequestBody {
            config: &self.config,
            messages,
            tools: &lowered_tools,
            customs: &customs,
            temperature,
            effort: session.reasoning_effort,
            verbosity: session.text_verbosity,
            max_output_tokens: session.max_tokens,
            cache: cache::CacheSetting::from_ttl(session.cache_ttl),
            affinity: Some(session.affinity),
            native: session.native,
        })
    }

    /// Explicit `/responses/compact` replacement window.
    pub async fn compact_endpoint(
        &self,
        messages: &[ChatMessage],
        tools: &[Value],
        session: ProviderSession<'_>,
    ) -> Result<CompactionResponse, ProviderError> {
        if !self.supports_compaction_endpoint() {
            return Err(ProviderError::HttpStatus {
                status: 400,
                body: format!(
                    "Native compaction is not supported for {}/{}",
                    self.config.mode,
                    self.protocol.as_str()
                ),
                retry_after: None,
                retryable: None,
            });
        }
        if !self.config.has_key() {
            return Err(ProviderError::MissingApiKey);
        }
        let body = self.responses_body_for_compaction(messages, tools, 0.0, session)?;
        let mut body = responses::compact_endpoint_body(body)?;
        let headers = self.protocol.headers(&self.config, &body, Some(session));
        let endpoint = format!(
            "{}/compact",
            responses::endpoint(&self.config).trim_end_matches('/')
        );
        let mut max_output = None;
        let response = send_provider_request(
            &self.client,
            self.protocol,
            &self.config,
            &endpoint,
            &headers,
            &mut body,
            &mut max_output,
            session.native,
        )
        .await?;
        let text = response.text().await.map_err(ProviderError::from)?;
        responses::parse_compaction_body(&text, &self.config)
    }

    /// In-band `compaction_trigger` checkpoint request.
    pub async fn compact_trigger(
        &self,
        messages: &[ChatMessage],
        tools: &[Value],
        session: ProviderSession<'_>,
    ) -> Result<CompactionCheckpointResponse, ProviderError> {
        if !self.supports_compaction_trigger() {
            return Err(ProviderError::HttpStatus {
                status: 400,
                body: format!(
                    "Native compaction trigger is not supported for {}/{}",
                    self.config.mode,
                    self.protocol.as_str()
                ),
                retry_after: None,
                retryable: None,
            });
        }
        if !self.config.has_key() {
            return Err(ProviderError::MissingApiKey);
        }
        let body = self.responses_body_for_compaction(messages, tools, 0.0, session)?;
        let mut body = responses::compact_trigger_body(body)?;
        let headers = self.protocol.headers(&self.config, &body, Some(session));
        let endpoint = responses::endpoint(&self.config);
        let mut max_output = None;
        let response = send_provider_request(
            &self.client,
            self.protocol,
            &self.config,
            &endpoint,
            &headers,
            &mut body,
            &mut max_output,
            session.native,
        )
        .await?;
        let mut parser = responses::ResponsesCheckpointParser::new(self.config.mode.clone());
        let mut events = response.bytes_stream().eventsource();
        let idle = stream_idle_timeout();
        loop {
            let next = match tokio::time::timeout(idle, events.next()).await {
                Err(_) => {
                    return Err(ProviderError::stream(format!(
                        "no data from the provider for {}s (stream stalled or connection lagging)",
                        idle.as_secs()
                    )));
                }
                Ok(None) => break,
                Ok(Some(Err(error))) => {
                    return Err(ProviderError::stream(format!(
                        "connection lost mid-stream: {error}"
                    )));
                }
                Ok(Some(Ok(event))) => event,
            };
            if !responses::accepts_sse_frame(&next.event, &next.data) {
                continue;
            }
            if parser.parse_event(&next.data)? {
                break;
            }
        }
        parser.finish()
    }

    pub async fn complete_text_for_session(
        &self,
        messages: &[ChatMessage],
        temperature: f64,
        session: ProviderSession<'_>,
    ) -> Result<Completion, ProviderError> {
        let mut stream = self
            .stream_chat_for_session(messages, &[], temperature, session)
            .await?;
        let mut text = String::new();
        let mut usage = Usage::default();
        // Drain past Done with a short grace (like the run loop):
        // usage frames arrive after the finish_reason chunk on
        // OpenAI-compatible streams, but a gateway holding the
        // connection open must not stall callers for minutes.
        let mut done_at: Option<std::time::Instant> = None;
        loop {
            let next = match done_at {
                Some(at) => {
                    let remaining =
                        std::time::Duration::from_millis(500).saturating_sub(at.elapsed());
                    match tokio::time::timeout(remaining, stream.next()).await {
                        Ok(Some(event)) => Some(event),
                        _ => None,
                    }
                }
                None => stream.next().await,
            };
            let Some(event) = next else { break };
            match event {
                Ok(ProviderEvent::Text(chunk)) => text.push_str(&chunk),
                Ok(ProviderEvent::Usage(value)) => usage = value,
                Ok(ProviderEvent::Done { .. }) => {
                    if done_at.is_none() {
                        done_at = Some(std::time::Instant::now());
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    if done_at.is_some() {
                        break;
                    }
                    return Err(error);
                }
            }
        }
        Ok(Completion {
            text: text.trim().to_string(),
            usage,
        })
    }

    pub async fn stream_chat(
        &self,
        messages: &[ChatMessage],
        tools: &[Value],
        temperature: f64,
    ) -> Result<EventStream, ProviderError> {
        self.stream_chat_inner(messages, tools, temperature, None)
            .await
    }

    /// Stream a request with the session/affinity headers opencode's gateway
    /// needs. Other providers ignore the extra headers.
    pub async fn stream_chat_for_session(
        &self,
        messages: &[ChatMessage],
        tools: &[Value],
        temperature: f64,
        session: ProviderSession<'_>,
    ) -> Result<EventStream, ProviderError> {
        self.stream_chat_inner(messages, tools, temperature, Some(session))
            .await
    }

    async fn stream_chat_inner(
        &self,
        messages: &[ChatMessage],
        tools: &[Value],
        temperature: f64,
        session: Option<ProviderSession<'_>>,
    ) -> Result<EventStream, ProviderError> {
        let primary_key = circuit_key(self.protocol, &self.config);
        if circuit_open(&primary_key) {
            if let Some(fallback) = &self.fallback {
                return self
                    .stream_with_config(
                        fallback,
                        self.fallback_protocol,
                        messages,
                        tools,
                        temperature,
                        session,
                    )
                    .await;
            }
            return Err(ProviderError::Transport(
                "provider circuit is open after repeated failures; retry after 60s or configure a fallback provider"
                    .to_string(),
            ));
        }
        match self
            .stream_with_config(
                &self.config,
                self.protocol,
                messages,
                tools,
                temperature,
                session,
            )
            .await
        {
            Ok(stream) => {
                record_success(&primary_key);
                Ok(stream)
            }
            Err(error) => {
                record_failure(&primary_key);
                let Some(fallback) = &self.fallback else {
                    return Err(error);
                };
                if matches!(
                    &error,
                    ProviderError::MissingApiKey | ProviderError::Json(_)
                ) {
                    return Err(error);
                }
                let fallback_key = circuit_key(self.fallback_protocol, fallback);
                if circuit_open(&fallback_key) {
                    return Err(ProviderError::Transport(format!(
                        "primary provider failed: {error}; fallback circuit is open"
                    )));
                }
                match self
                    .stream_with_config(
                        fallback,
                        self.fallback_protocol,
                        messages,
                        tools,
                        temperature,
                        session,
                    )
                    .await
                {
                    Ok(stream) => {
                        record_success(&fallback_key);
                        Ok(stream)
                    }
                    Err(fallback_error) => {
                        record_failure(&fallback_key);
                        Err(ProviderError::Transport(format!(
                            "primary provider failed: {error}; fallback provider failed: {fallback_error}"
                        )))
                    }
                }
            }
        }
    }

    async fn stream_with_config(
        &self,
        config: &ProviderConfig,
        protocol: ProviderProtocol,
        messages: &[ChatMessage],
        tools: &[Value],
        temperature: f64,
        session: Option<ProviderSession<'_>>,
    ) -> Result<EventStream, ProviderError> {
        if !config.has_key() && protocol != ProviderProtocol::BedrockConverse {
            return Err(ProviderError::MissingApiKey);
        }

        // OpenCode computes `max_tokens` from its models.dev output limit and
        // context estimate. Stark has no output-limit catalog, so it leaves
        // the cap to the provider unless `STARK_MAX_OUTPUT_TOKENS` is set, or
        // a 402 retry fits it to the affordable balance. This is a model-policy
        // difference outside the Code Mode tools/messages surface.
        let mut max_output = session
            .and_then(|session| session.max_tokens)
            .or_else(max_output_tokens);
        // Model-facing surface: upstream effective tool names, schemas and
        // GPT-5+ patch/visibility policy. Internal dispatch keys are restored
        // when the call comes back.
        let projected = stark_contract::model_tool::project_specs(tools, &config.model);
        let formats: &[String] = if config.model.eq_ignore_ascii_case(&self.config.model) {
            &self.freeform
        } else {
            &[]
        };
        let mut freeform = false;
        let mut customs = std::collections::HashMap::new();
        let mut body = match protocol {
            ProviderProtocol::AnthropicMessages | ProviderProtocol::AnthropicCompatible => {
                let input = anthropic::RequestBody {
                    config,
                    messages,
                    tools: &projected,
                    temperature,
                    effort: session.and_then(|session| session.reasoning_effort),
                    max_tokens: max_output.unwrap_or(anthropic::DEFAULT_MAX_TOKENS),
                    native: session.and_then(|session| session.native),
                    cache: cache::CacheSetting::from_ttl(
                        session.and_then(|session| session.cache_ttl),
                    ),
                };
                let body = anthropic::build_body(&input)?;
                if input.max_tokens > max_output.unwrap_or(0) {
                    max_output = Some(input.max_tokens);
                }
                body
            }
            ProviderProtocol::OpenAiResponses => {
                let (lowered_tools, converted_customs) =
                    responses::lower_tools(&projected, formats);
                customs = converted_customs;
                freeform = !customs.is_empty();
                responses::build_body(&responses::RequestBody {
                    config,
                    messages,
                    tools: &lowered_tools,
                    customs: &customs,
                    temperature,
                    effort: session.and_then(|session| session.reasoning_effort),
                    verbosity: session.and_then(|session| session.text_verbosity),
                    max_output_tokens: max_output,
                    cache: cache::CacheSetting::from_ttl(
                        session.and_then(|session| session.cache_ttl),
                    ),
                    affinity: session.map(|session| session.affinity),
                    native: session.and_then(|session| session.native),
                })?
            }
            ProviderProtocol::Gemini => gemini::build_body(&gemini::RequestBody {
                config,
                messages,
                tools: &projected,
                temperature,
                effort: session.and_then(|session| session.reasoning_effort),
                max_output_tokens: max_output,
                native: session.and_then(|session| session.native),
            })?,
            ProviderProtocol::BedrockConverse => bedrock::build_body(&bedrock::RequestBody {
                config,
                messages,
                tools: &projected,
                temperature,
                effort: session.and_then(|session| session.reasoning_effort),
                max_output_tokens: max_output,
                native: session.and_then(|session| session.native),
                cache: cache::CacheSetting::from_ttl(session.and_then(|session| session.cache_ttl)),
            })?,
            ProviderProtocol::OpenAiChat => {
                let (mut outgoing_tools, converted_customs) = freeform_tools(&projected, formats);
                customs = converted_customs;
                freeform = !customs.is_empty();
                let mut outgoing_messages = if freeform {
                    freeform_messages(messages, &customs)?
                } else {
                    let mut value = lower_openai_chat_messages(messages)?;
                    freeform_strip_headers(&mut value);
                    value
                };
                normalize_function_arguments(&mut outgoing_messages);
                apply_openai_chat_cache_markers(
                    &mut outgoing_messages,
                    &mut outgoing_tools,
                    messages,
                    config,
                    session,
                );
                let mut body = json!({
                    "model": config.model,
                    "messages": outgoing_messages,
                    "stream": true,
                    "temperature": temperature,
                    "stream_options": {"include_usage": true},
                });
                if let Some(cap) = max_output {
                    body["max_tokens"] = json!(cap);
                }
                if !outgoing_tools.is_empty() {
                    // OpenCode omits `tool_choice` unless the caller selected one
                    // (its step-limit "none" is the only such case). The provider
                    // default is already `auto`.
                    body["tools"] = Value::Array(outgoing_tools);
                }
                let has_tools = body
                    .get("tools")
                    .and_then(Value::as_array)
                    .is_some_and(|tools| !tools.is_empty());
                apply_openai_chat_options(&mut body, config, has_tools, session)?;
                body
            }
        };

        let headers = protocol.headers(config, &body, session);
        let endpoint = if protocol == ProviderProtocol::BedrockConverse {
            bedrock::endpoint_for(config, session.and_then(|session| session.native))
        } else {
            protocol.endpoint(config)
        };
        let response = send_provider_request(
            &self.client,
            protocol,
            config,
            &endpoint,
            &headers,
            &mut body,
            &mut max_output,
            session.and_then(|session| session.native),
        )
        .await?;
        let gemini_base_body = (protocol == ProviderProtocol::Gemini).then(|| body.clone());
        let gemini_max_output = max_output;
        let idle = stream_idle_timeout();
        let anthropic_provider = config.mode.clone();
        let stream: EventStream = if protocol == ProviderProtocol::BedrockConverse {
            let mut body_stream = response.bytes_stream();
            let mut decoder = bedrock::EventStreamDecoder::default();
            let metadata_key = crate::metadata_key(ProviderProtocol::BedrockConverse, config);
            let mut parser = bedrock::BedrockStreamParser::new(metadata_key);
            Box::pin(async_stream::try_stream! {
                let mut saw_done = false;
                loop {
                    let next = match tokio::time::timeout(idle, body_stream.next()).await {
                        Err(_) if saw_done => break,
                        Err(_) => Err(ProviderError::stream(format!(
                            "no data from the provider for {}s (stream stalled or connection lagging)",
                            idle.as_secs()
                        )))?,
                        Ok(None) => break,
                        Ok(Some(Err(_))) if saw_done => break,
                        Ok(Some(Err(error))) => Err(ProviderError::stream(format!(
                            "connection lost mid-stream: {error}"
                        )))?,
                        Ok(Some(Ok(chunk))) => chunk,
                    };
                    for frame in decoder.push(&next)? {
                        for event in parser.parse_frame(&frame)? {
                            if matches!(&event, ProviderEvent::Done { .. }) {
                                saw_done = true;
                            }
                            yield event;
                        }
                    }
                }
                decoder.finish()?;
                if !saw_done {
                    for event in parser.finish() {
                        if matches!(&event, ProviderEvent::Done { .. }) {
                            saw_done = true;
                        }
                        yield event;
                    }
                }
                if !saw_done {
                    Err(ProviderError::stream(
                        "stream disconnected before completion: provider closed the stream without messageStop",
                    ))?;
                }
            })
        } else if protocol == ProviderProtocol::Gemini {
            let client = self.client.clone();
            let route_config = config.clone();
            let request_headers = headers.clone();
            let request_endpoint = endpoint.clone();
            let base_body = gemini_base_body.unwrap_or_else(|| body.clone());
            let base_max_output = gemini_max_output;
            Box::pin(async_stream::try_stream! {
                let mut parser = gemini::GeminiStreamParser::default();
                let mut events = response.bytes_stream().eventsource();
                let mut token: Option<String> = None;
                let mut finish_reason: Option<String> = None;
                let mut dropped: Option<ProviderError> = None;
                loop {
                    loop {
                        let next = match tokio::time::timeout(idle, events.next()).await {
                            Err(_) => Err(ProviderError::stream(format!(
                                "no data from the provider for {}s (stream stalled or connection lagging)",
                                idle.as_secs()
                            )))?,
                            Ok(None) => break,
                            Ok(Some(Err(error))) => {
                                dropped = Some(ProviderError::stream(format!(
                                    "connection lost mid-stream: {error}"
                                )));
                                break;
                            }
                            Ok(Some(Ok(event))) => event,
                        };
                        if !gemini::accepts_sse_frame(&next.event, &next.data) {
                            continue;
                        }
                        gemini::update_checkpoint(&next.data, &mut token, &mut finish_reason);
                        let parsed = parser.parse_event(&next.data)?;
                        for event in parsed {
                            yield event;
                        }
                    }
                    let continue_with = token.clone().filter(|_| {
                        finish_reason
                            .as_deref()
                            .is_none_or(|reason| reason == "CONTINUATION")
                    });
                    if let Some(continuation) = continue_with {
                        parser.next_request();
                        let mut next_body = base_body.clone();
                        if let Some(object) = next_body.as_object_mut() {
                            object.insert("continuationToken".to_string(), json!(continuation));
                        }
                        let mut next_max_output = base_max_output;
                        let next_response = send_provider_request(
                            &client,
                            ProviderProtocol::Gemini,
                            &route_config,
                            &request_endpoint,
                            &request_headers,
                            &mut next_body,
                            &mut next_max_output,
                            None,
                        )
                        .await?;
                        events = next_response.bytes_stream().eventsource();
                        token = None;
                        finish_reason = None;
                        dropped = None;
                        continue;
                    }
                    if let Some(error) = dropped.take() {
                        Err(error)?;
                    }
                    if finish_reason.as_deref() == Some("CONTINUATION") {
                        Err(ProviderError::stream(
                            "Gemini continued the response without a token",
                        ))?;
                    }
                    break;
                }
                let mut saw_done = false;
                for event in parser.finish() {
                    if matches!(&event, ProviderEvent::Done { .. }) {
                        saw_done = true;
                    }
                    yield event;
                }
                if !saw_done {
                    Err(ProviderError::stream(
                        "stream disconnected before completion: provider closed the stream without finish metadata",
                    ))?;
                }
            })
        } else {
            let events = response.bytes_stream().eventsource();
            let responses_parser = responses::ResponsesStreamParser::for_config(config);
            Box::pin(async_stream::try_stream! {
                let mut events = Box::pin(events);
                let mut saw_done = false;
                let mut anthropic_parser =
                    anthropic::AnthropicStreamParser::new(anthropic_provider.clone());
                let mut responses_parser = responses_parser;
                loop {
                    // A stalled connection must surface as an error, not a hang.
                    let next = match tokio::time::timeout(idle, events.next()).await
                    {
                        Err(_) if saw_done => break,
                        Err(_) => Err(ProviderError::stream(
                            format!("no data from the provider for {}s (stream stalled or connection lagging)", idle.as_secs()),
                        ))?,
                        Ok(None) => break,
                        Ok(Some(Err(_))) if saw_done => break,
                        Ok(Some(Err(error))) => Err(ProviderError::stream(format!(
                            "connection lost mid-stream: {error}"
                        )))?,
                        Ok(Some(Ok(event))) => event,
                    };
                    if protocol.is_anthropic()
                        && !anthropic::accepts_sse_frame(&next.event, &next.data)
                    {
                        continue;
                    }
                    if protocol == ProviderProtocol::OpenAiResponses
                        && !responses::accepts_sse_frame(&next.event, &next.data)
                    {
                        continue;
                    }
                    let parsed = match protocol {
                        ProviderProtocol::AnthropicMessages
                        | ProviderProtocol::AnthropicCompatible => {
                            anthropic_parser.parse_event(&next.data)
                        }
                        ProviderProtocol::OpenAiResponses => responses_parser.parse_event(&next.data),
                        ProviderProtocol::Gemini | ProviderProtocol::BedrockConverse => {
                            unreachable!("handled above")
                        }
                        ProviderProtocol::OpenAiChat => parse_sse_data(&next.data),
                    };
                    let parsed = match parsed {
                        Ok(parsed) => parsed,
                        Err(_) if saw_done => break,
                        Err(error) => Err(error)?,
                    };
                    for event in parsed {
                        if matches!(&event, ProviderEvent::Done { .. }) {
                            saw_done = true;
                        }
                        yield event;
                    }
                }
                if !saw_done {
                    // Codex's `CodexErrorDetails::Stream`: a stream that ends
                    // before the response is complete is transient, not a
                    // successful empty answer. The turn loop retries it.
                    let message = match protocol {
                        ProviderProtocol::AnthropicMessages
                        | ProviderProtocol::AnthropicCompatible => {
                            "stream disconnected before completion: provider closed the stream without message_stop"
                        }
                        ProviderProtocol::OpenAiResponses => {
                            "stream disconnected before completion: provider closed the stream without response.completed"
                        }
                        ProviderProtocol::Gemini | ProviderProtocol::BedrockConverse => {
                            unreachable!("handled above")
                        }
                        ProviderProtocol::OpenAiChat => {
                            "stream disconnected before completion: provider closed the stream without a finish_reason or [DONE]"
                        }
                    };
                    Err(ProviderError::stream(message))?;
                }
            })
        };

        Ok(if freeform {
            freeform_stream(stream, customs)
        } else {
            stream
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_provider_request(
    client: &reqwest::Client,
    protocol: ProviderProtocol,
    config: &ProviderConfig,
    endpoint: &str,
    headers: &[(&'static str, String)],
    body: &mut Value,
    max_output: &mut Option<u64>,
    native: Option<&Value>,
) -> Result<reqwest::Response, ProviderError> {
    let max_attempts = request_max_retries();
    let mut attempt = 0u64;
    loop {
        let mut request = if protocol.uses_bearer() {
            client.post(endpoint).bearer_auth(&config.api_key)
        } else {
            client.post(endpoint)
        };
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        let send_result = if protocol == ProviderProtocol::BedrockConverse {
            let payload = serde_json::to_vec(&*body)?;
            let auth = bedrock::resolve_request_auth_async(client, config, native).await?;
            let mut request = request;
            match auth {
                bedrock::RequestAuth::Bearer(token) => {
                    request = request.bearer_auth(token);
                }
                bedrock::RequestAuth::SigV4 {
                    credentials,
                    region,
                } => {
                    let header_values: Vec<(String, String)> = headers
                        .iter()
                        .map(|(name, value)| ((*name).to_string(), value.clone()))
                        .collect();
                    for (name, value) in bedrock::sign_request_headers(
                        "POST",
                        endpoint,
                        &header_values,
                        &payload,
                        &credentials,
                        &region,
                    ) {
                        request = request.header(name, value);
                    }
                }
            }
            request.body(payload).send().await
        } else {
            request.json(&*body).send().await
        };
        let response = match send_result {
            Ok(response) => response,
            Err(error) => {
                let failure = if error.is_timeout() {
                    ProviderError::Transport(format!(
                        "Timed out connecting to {} after {}s. Check your network or the provider status.",
                        endpoint, 15
                    ))
                } else if error.is_connect() {
                    ProviderError::Transport(format!(
                        "Cannot reach {} (connection failed). Check your network, proxy, or VPN.",
                        endpoint
                    ))
                } else {
                    ProviderError::Transport(format!("Connection to {} failed: {error}", endpoint))
                };
                if failure.is_retryable() && attempt < max_attempts {
                    attempt += 1;
                    tokio::time::sleep(
                        failure
                            .retry_delay(attempt)
                            .unwrap_or_else(|| backoff_delay(attempt)),
                    )
                    .await;
                    continue;
                }
                return Err(failure);
            }
        };
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status().as_u16();
        let retry_hint = retry_hint_from_headers(response.headers());
        let retry_after = RetryAfter::from_headers(response.headers());
        let body_text = response.text().await.unwrap_or_default();
        if status == 429 && is_usage_limit_body(&body_text) {
            return Err(ProviderError::UsageLimit(usage_limit_message(
                status,
                &body_text,
                retry_after,
            )));
        }
        let default_retryable = matches!(status, 429 | 500 | 502 | 503 | 504 | 529 | 408 | 425);
        if retry_hint.unwrap_or(default_retryable) && attempt < max_attempts {
            attempt += 1;
            let delay = retry_after
                .map(RetryAfter::remaining)
                .unwrap_or_else(|| backoff_delay(attempt));
            tokio::time::sleep(delay).await;
            continue;
        }
        if status == 402 {
            let affordable = affordable_output_tokens(&body_text);
            if let Some(tokens) = affordable {
                let retry_cap = tokens.clamp(256, 65_536);
                let current = max_output.unwrap_or(u64::MAX);
                if attempt < 2 && retry_cap < current {
                    attempt += 1;
                    *max_output = Some(retry_cap);
                    match protocol {
                        ProviderProtocol::OpenAiResponses => {
                            body["max_output_tokens"] = json!(retry_cap);
                        }
                        ProviderProtocol::Gemini => {
                            body["generationConfig"]["maxOutputTokens"] = json!(retry_cap);
                        }
                        ProviderProtocol::BedrockConverse => {
                            body["inferenceConfig"]["maxTokens"] = json!(retry_cap);
                        }
                        _ => {
                            body["max_tokens"] = json!(retry_cap);
                        }
                    }
                    continue;
                }
            }
            return Err(ProviderError::HttpStatus {
                status,
                body: credit_error(&body_text, affordable),
                retry_after: None,
                retryable: retry_hint,
            });
        }
        return Err(ProviderError::HttpStatus {
            status,
            body: friendly_status(status, &body_text, (attempt + 1) as usize, retry_after),
            retry_after,
            retryable: retry_hint,
        });
    }
}

fn session_headers(
    config: &ProviderConfig,
    session: Option<ProviderSession<'_>>,
) -> Vec<(&'static str, String)> {
    if config.mode != "opencode" {
        return Vec::new();
    }
    let Some(session) = session else {
        return Vec::new();
    };
    let affinity = session.affinity.trim();
    if affinity.is_empty() {
        return Vec::new();
    }
    vec![
        ("x-opencode-session", affinity.to_string()),
        ("x-session-affinity", affinity.to_string()),
        ("X-Session-Id", affinity.to_string()),
        ("x-opencode-session-id", session.session_id.to_string()),
        ("x-opencode-client", "stark-rs".to_string()),
    ]
}

pub fn parse_sse_data(data: &str) -> Result<Vec<ProviderEvent>, ProviderError> {
    if data.trim() == "[DONE]" {
        return Ok(vec![ProviderEvent::Done {
            finish_reason: None,
        }]);
    }

    let value: Value = serde_json::from_str(data)?;
    if let Some(error) = value.get("error") {
        // SSE error frames often carry the server's retry advice; keep it so
        // the turn waits for the advised deadline instead of local backoff.
        return Err(ProviderError::Stream {
            message: error.to_string(),
            retry_after: RetryAfter::from_value(&value),
        });
    }

    let mut out = Vec::new();
    if let Some(usage) = value.get("usage").filter(|usage| !usage.is_null()) {
        out.push(ProviderEvent::Usage(parse_usage(usage)));
    }

    let Some(choice) = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
    else {
        return Ok(out);
    };

    if let Some(delta) = choice.get("delta") {
        if let Some(reasoning) = delta
            .get("reasoning_content")
            .or_else(|| delta.get("reasoning"))
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            out.push(ProviderEvent::Reasoning(reasoning.to_string()));
        }
        if let Some(text) = delta
            .get("content")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            out.push(ProviderEvent::Text(text.to_string()));
        }
        if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for (position, tool_call) in tool_calls.iter().enumerate() {
                let index = tool_call
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize)
                    .unwrap_or(position);
                let id = tool_call
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if let Some(custom) = tool_call.get("custom") {
                    out.push(ProviderEvent::CustomTool {
                        index,
                        id,
                        name: custom
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        input: custom
                            .get("input")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    });
                    continue;
                }
                let function = tool_call.get("function");
                let name = function
                    .and_then(|function| function.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let arguments = function
                    .and_then(|function| function.get("arguments"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                out.push(ProviderEvent::ToolCall {
                    index,
                    id,
                    name,
                    arguments,
                    provider_executed: false,
                });
            }
        }
    }

    if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
        if reason == "content_filter" {
            // Codex treats a content-filter stop as a retryable stream
            // failure, not as a successful empty answer.
            return Err(ProviderError::ContentFilter(
                "content filter blocked the response".to_string(),
            ));
        }
        if reason == "error" {
            // Gateways report an internal failure through finish_reason
            // instead of an HTTP status. Codex never records that as a
            // completed answer; surface it so the turn retries.
            return Err(ProviderError::stream(
                "stream disconnected before completion: provider reported finish_reason=error",
            ));
        }
        out.push(ProviderEvent::Done {
            finish_reason: Some(reason.to_string()),
        });
    }

    Ok(out)
}

/// A valid provider-reported cost: finite and non-negative (upstream
/// `reportedBilling`; `0` is authoritative).
pub(crate) fn usage_provider_cost(value: &Value) -> Option<f64> {
    value
        .get("cost")
        .or_else(|| value.get("total_cost"))
        .and_then(Value::as_f64)
        .filter(|cost| cost.is_finite() && *cost >= 0.0)
}

fn parse_usage(value: &Value) -> Usage {
    let input_tokens = value
        .get("prompt_tokens")
        .or_else(|| value.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let completion_tokens = value
        .get("completion_tokens")
        .or_else(|| value.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let details = value.get("prompt_tokens_details");
    let cached_tokens = details
        .and_then(|details| details.get("cached_tokens"))
        .or_else(|| value.get("prompt_cache_hit_tokens"))
        .or_else(|| value.get("cached_tokens"))
        .or_else(|| value.get("cache_read_input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_write_tokens = details
        .and_then(|details| {
            details
                .get("cache_write_tokens")
                .or_else(|| details.get("cache_creation_input_tokens"))
        })
        .or_else(|| value.get("cache_created_input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning_tokens = value
        .pointer("/completion_tokens_details/reasoning_tokens")
        .or_else(|| value.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reported_total = value.get("total_tokens").and_then(Value::as_u64);
    // Copilot's Gemini counts reasoning beside completion; the total tells which.
    let output_tokens = if reported_total
        == Some(
            input_tokens
                .saturating_add(completion_tokens)
                .saturating_add(reasoning_tokens),
        ) {
        completion_tokens.saturating_add(reasoning_tokens)
    } else {
        completion_tokens
    };
    let provider_cost = usage_provider_cost(value);
    Usage {
        context_tokens: None,
        input_tokens,
        cached_tokens,
        cache_write_tokens,
        output_tokens,
        reasoning_tokens,
        total_tokens: reported_total.unwrap_or(input_tokens.saturating_add(output_tokens)),
        cost: provider_cost.unwrap_or(0.0),
        cost_from_provider: provider_cost.is_some(),
        cache_ttl: usage_cache_ttl(value),
    }
}

fn cache_ttl_from_raw(raw: &Value) -> Option<String> {
    if let Some(creation) = raw.get("cache_creation") {
        if creation
            .get("ephemeral_1h_input_tokens")
            .and_then(Value::as_u64)
            .is_some_and(|tokens| tokens > 0)
        {
            return Some("1h".to_string());
        }
        if creation
            .get("ephemeral_5m_input_tokens")
            .and_then(Value::as_u64)
            .is_some_and(|tokens| tokens > 0)
        {
            return Some("5m".to_string());
        }
    }
    let details = raw
        .get("input_tokens_details")
        .or_else(|| raw.get("prompt_tokens_details"));
    if let Some(writes) = details.and_then(|details| details.get("cache_write_tokens_details")) {
        // A long-lived prefix can be followed by shorter-lived conversation history.
        if writes
            .get("ttl_30m_tokens")
            .and_then(Value::as_u64)
            .is_some_and(|tokens| tokens > 0)
        {
            return Some("30m".to_string());
        }
        if writes
            .get("ttl_12h_tokens")
            .and_then(Value::as_u64)
            .is_some_and(|tokens| tokens > 0)
        {
            return Some("12h".to_string());
        }
    }
    None
}

fn usage_cache_ttl(value: &Value) -> Option<String> {
    if let Some(found) = cache_ttl_from_raw(value) {
        return Some(found);
    }
    value
        .get("native")
        .and_then(Value::as_object)
        .and_then(|native| native.values().find_map(cache_ttl_from_raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_protocol_selects_from_provider_kind() {
        assert_eq!(
            ProviderProtocol::from_kind("openai-compatible"),
            Some(ProviderProtocol::OpenAiChat)
        );
        assert_eq!(
            ProviderProtocol::from_kind("chat-completions"),
            Some(ProviderProtocol::OpenAiChat)
        );
        assert_eq!(
            ProviderProtocol::from_kind("anthropic"),
            Some(ProviderProtocol::AnthropicMessages)
        );
        assert_eq!(
            ProviderProtocol::from_kind("anthropic-compatible"),
            Some(ProviderProtocol::AnthropicCompatible)
        );
        assert_eq!(
            ProviderProtocol::from_kind("anthropic-messages"),
            Some(ProviderProtocol::AnthropicCompatible)
        );
        assert_eq!(
            ProviderProtocol::from_kind("openai-responses"),
            Some(ProviderProtocol::OpenAiResponses)
        );
        assert_eq!(
            ProviderProtocol::from_kind("responses"),
            Some(ProviderProtocol::OpenAiResponses)
        );
        assert_eq!(
            ProviderProtocol::from_kind("gemini"),
            Some(ProviderProtocol::Gemini)
        );
        assert_eq!(
            ProviderProtocol::from_kind("google"),
            Some(ProviderProtocol::Gemini)
        );
        for kind in ["amazon-bedrock", "bedrock", "bedrock-converse", "converse"] {
            assert_eq!(
                ProviderProtocol::from_kind(kind),
                Some(ProviderProtocol::BedrockConverse),
                "{kind}"
            );
        }
        let bedrock_config = ProviderConfig {
            mode: "amazon-bedrock".to_string(),
            base_url: "https://bedrock-runtime.test".to_string(),
            api_key: "test".to_string(),
            model: "us.anthropic.claude-sonnet-4-6".to_string(),
        };
        assert_eq!(
            metadata_key(ProviderProtocol::BedrockConverse, &bedrock_config),
            "bedrock"
        );
        assert_eq!(ProviderProtocol::from_kind("unknown"), None);
    }

    #[test]
    fn credit_affordability_parses_and_clamps() {
        let body = r#"{"error":{"message":"This request requires more credits, or fewer max_tokens. You requested up to 131072 tokens, but can only afford 26688. To increase, visit https://openrouter.ai/settings/credits and upgrade to a paid account"}}"#;
        assert_eq!(affordable_output_tokens(body), Some(26_688));
        assert_eq!(affordable_output_tokens("no numbers here"), None);
        // No default cap (Codex parity); an explicit env value is clamped.
        assert!(max_output_tokens().is_none());
    }

    #[test]
    fn parses_context_windows_from_model_list() {
        let value = json!({"data": [
            {"id": "test-context-model", "context_length": 262144},
            {"id": "mimo-v2.6-pro", "top_provider": {"context_length": 131072}},
            {"id": "no-window"}
        ]});
        let windows = parse_model_windows(&value);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].1, 262_144);
        assert_eq!(windows[1].1, 131_072);
        remember_context_window("test-context-model", 262_144);
        assert_eq!(context_window("test-context-model"), Some(262_144));
    }

    #[test]
    fn credit_error_is_one_line() {
        let text = credit_error("ignored", Some(26_688));
        assert!(
            text.contains("balance covers 26688 output tokens"),
            "{text}"
        );
        assert!(!text.contains('\n'));
    }

    #[test]
    fn parses_text_and_reasoning() {
        let events = parse_sse_data(
            r#"{"choices":[{"delta":{"reasoning_content":"think","content":"hello"},"finish_reason":null}]}"#,
        )
        .unwrap();
        assert!(matches!(&events[0], ProviderEvent::Reasoning(text) if text == "think"));
        assert!(matches!(&events[1], ProviderEvent::Text(text) if text == "hello"));
    }

    #[test]
    fn parses_tool_call_delta() {
        let events = parse_sse_data(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read_file","arguments":"{\"file_path\":"}}]}}]}"#,
        )
        .unwrap();
        assert!(matches!(
            &events[0],
            ProviderEvent::ToolCall { index: 0, id: Some(id), name: Some(name), ..}
            if id == "c1" && name == "read_file"
        ));
    }

    #[test]
    fn preserves_cache_write_lifetimes_for_idle_compaction() {
        let anthropic = parse_usage(&json!({
            "prompt_tokens": 210000,
            "completion_tokens": 10,
            "cache_creation": {
                "ephemeral_1h_input_tokens": 200000,
                "ephemeral_5m_input_tokens": 0
            }
        }));
        assert_eq!(anthropic.cache_ttl.as_deref(), Some("1h"));
        let five = parse_usage(&json!({
            "cache_creation": {
                "ephemeral_1h_input_tokens": 0,
                "ephemeral_5m_input_tokens": 1000
            }
        }));
        assert_eq!(five.cache_ttl.as_deref(), Some("5m"));
        // Mixed OpenAI prefixes report the shorter lifetime first.
        let mixed = parse_usage(&json!({
            "input_tokens_details": {
                "cache_write_tokens_details": {
                    "ttl_30m_tokens": 1000,
                    "ttl_12h_tokens": 20000
                }
            }
        }));
        assert_eq!(mixed.cache_ttl.as_deref(), Some("30m"));
        let long = parse_usage(&json!({
            "prompt_tokens_details": {
                "cache_write_tokens_details": {
                    "ttl_30m_tokens": 0,
                    "ttl_12h_tokens": 20000
                }
            }
        }));
        assert_eq!(long.cache_ttl.as_deref(), Some("12h"));
        let zero = parse_usage(&json!({
            "prompt_tokens_details": {
                "cache_write_tokens_details": {
                    "ttl_30m_tokens": 0,
                    "ttl_12h_tokens": 0
                }
            }
        }));
        assert_eq!(zero.cache_ttl, None);
    }

    #[test]
    fn parses_cached_reasoning_and_cost() {
        let usage = parse_usage(&json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "total_tokens": 120,
            "prompt_tokens_details": {"cached_tokens": 80},
            "completion_tokens_details": {"reasoning_tokens": 5},
            "cost": 0.0123
        }));
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.cached_tokens, 80);
        assert_eq!(usage.output_tokens, 20);
        assert_eq!(usage.reasoning_tokens, 5);
        assert!((usage.cost - 0.0123).abs() < f64::EPSILON);
        let pricing = ModelPricing {
            input: 1.0,
            cached_input: 0.1,
            cache_write_input: 0.0,
            output: 2.0,
        };
        let cost = pricing.cost(&usage);
        assert!((cost - 0.000068).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn parses_usage_and_done() {
        let usage = parse_sse_data(
            r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":4,"total_tokens":14}}"#,
        )
        .unwrap();
        assert!(matches!(&usage[0], ProviderEvent::Usage(u) if u.total_tokens == 14));

        let done = parse_sse_data("[DONE]").unwrap();
        assert!(matches!(
            &done[0],
            ProviderEvent::Done {
                finish_reason: None
            }
        ));
    }

    #[test]
    fn image_messages_use_openai_content_parts() {
        let message = ChatMessage::user_with_images(
            "look here",
            vec![ImagePart {
                url: "data:image/png;base64,AAAA".to_string(),
                note: "screen".to_string(),
                mime_type: None,
                native: None,
            }],
        );
        let value = serde_json::to_value(&message).unwrap();
        assert_eq!(value["role"], "user");
        let parts = value["content"].as_array().unwrap();
        assert_eq!(parts[0]["type"], "text");
        assert!(parts[0]["text"].as_str().unwrap().contains("screen"));
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[1]["image_url"]["url"], "data:image/png;base64,AAAA");
    }

    #[test]
    fn command_mode_maps_canonical_model_to_gateway_slug() {
        let config = ProviderConfig {
            mode: "command".to_string(),
            base_url: "https://api.commandcode.ai/provider/v1".to_string(),
            api_key: "test".to_string(),
            model: "deepseek/deepseek-v4.1-flash".to_string(),
        };
        assert_eq!(
            config.resolve_model("deepseek-v4.1-flash"),
            "deepseek/deepseek-v4.1-flash"
        );
        assert_eq!(
            config.resolve_model("poolside/laguna-s-2.1-free"),
            "poolside/laguna-s-2.1-free"
        );
    }

    #[test]
    fn gateway_modes_map_curated_ids_to_vendor_slugs() {
        for mode in ["command", "openrouter"] {
            let config = ProviderConfig {
                mode: mode.to_string(),
                base_url: "https://example.invalid".to_string(),
                api_key: "test".to_string(),
                model: "deepseek/deepseek-v4.1-flash-1017".to_string(),
            };
            assert_eq!(
                config.resolve_model("deepseek-v4.1-flash"),
                "deepseek/deepseek-v4.1-flash-1017"
            );
            assert_eq!(
                config.resolve_model("mimo-v2.6-flash"),
                "xiaomi/mimo-v2.6-flash"
            );
            assert_eq!(
                config.resolve_model("mimo-v2.6-pro"),
                "xiaomi/mimo-v2.6-pro"
            );
            assert_eq!(
                config.resolve_model("muse-spark-1.3-contributor"),
                "meta/muse-spark-1.3-contributor"
            );
        }
    }

    #[test]
    fn models_url_uses_the_base_not_the_chat_endpoint() {
        assert_eq!(
            models_url("https://opencode.ai/zen/go/v1"),
            "https://opencode.ai/zen/go/v1/models"
        );
        assert_eq!(
            models_url("https://openrouter.ai/api/v1/"),
            "https://openrouter.ai/api/v1/models"
        );
        assert!(!models_url("https://example.invalid/v1").contains("chat/completions"));
    }

    #[test]
    fn opencode_aliases_canonicalize_to_curated_ids() {
        let config = ProviderConfig {
            mode: "opencode".to_string(),
            base_url: "https://opencode.ai/zen/go/v1".to_string(),
            api_key: "test".to_string(),
            model: "deepseek-v4.1-flash".to_string(),
        };
        assert_eq!(
            config.resolve_model("Automatic Fallback"),
            "deepseek-v4.1-flash"
        );
        assert_eq!(
            config.resolve_model("deepseek/deepseek-v4.1-flash-1017"),
            "deepseek-v4.1-flash"
        );
        assert_eq!(
            config.resolve_model("xiaomi/mimo-v2.6-flash"),
            "mimo-v2.6-flash"
        );
        assert_eq!(
            config.resolve_model("xiaomi/mimo-v2.6-pro"),
            "mimo-v2.6-pro"
        );
        assert_eq!(
            config.resolve_model("meta/muse-spark-1.3-contributor"),
            "muse-spark-1.3-contributor"
        );
        assert_eq!(
            config.resolve_model("some-custom-model"),
            "some-custom-model"
        );
    }

    #[test]
    fn opencode_session_headers_use_affinity_not_just_session_id() {
        let config = ProviderConfig {
            mode: "opencode".to_string(),
            base_url: "https://opencode.ai/zen/go/v1".to_string(),
            api_key: "test".to_string(),
            model: "deepseek-v4.1-flash".to_string(),
        };
        let headers = session_headers(
            &config,
            Some(ProviderSession {
                session_id: "chat-child",
                affinity: "chat-parent",
                reasoning_effort: None,
                max_tokens: None,
                text_verbosity: None,
                native: None,
                cache_ttl: None,
            }),
        );
        assert!(headers.contains(&("x-opencode-session", "chat-parent".to_string())));
        assert!(headers.contains(&("x-opencode-session-id", "chat-child".to_string())));
        assert!(headers.contains(&("x-session-affinity", "chat-parent".to_string())));
        assert!(headers.contains(&("X-Session-Id", "chat-parent".to_string())));

        let openrouter = ProviderConfig {
            mode: "openrouter".to_string(),
            ..config.clone()
        };
        assert!(
            session_headers(
                &openrouter,
                Some(ProviderSession {
                    session_id: "chat",
                    affinity: "chat",
                    reasoning_effort: None,
                    max_tokens: None,
                    text_verbosity: None,
                    native: None,
                    cache_ttl: None,
                })
            )
            .is_empty()
        );
        assert!(session_headers(&config, None).is_empty());
    }

    #[test]
    fn curated_models_cover_the_four_supported_ids() {
        let ids: Vec<&str> = CURATED_MODELS.iter().map(|(id, _)| *id).collect();
        assert_eq!(
            ids,
            vec![
                "deepseek-v4.1-flash",
                "mimo-v2.6-flash",
                "mimo-v2.6-pro",
                "muse-spark-1.3-contributor",
            ]
        );
    }

    #[test]
    fn retryable_errors_retry_and_terminal_errors_do_not() {
        let retryable = vec![
            ProviderError::Transport("down".to_string()),
            ProviderError::Stream {
                message: "lost".to_string(),
                retry_after: None,
            },
            ProviderError::Json(serde_json::from_str::<Value>("{").unwrap_err()),
            ProviderError::HttpStatus {
                status: 429,
                body: "rate limited".to_string(),
                retry_after: None,
                retryable: None,
            },
            ProviderError::HttpStatus {
                status: 503,
                body: "unavailable".to_string(),
                retry_after: None,
                retryable: None,
            },
        ];
        for error in retryable {
            assert!(error.is_retryable(), "{error:?}");
            assert!(error.retry_delay(1).is_some());
        }
        let terminal = vec![
            ProviderError::MissingApiKey,
            ProviderError::UsageLimit("out of credits".to_string()),
            ProviderError::HttpStatus {
                status: 401,
                body: "auth".to_string(),
                retry_after: None,
                retryable: None,
            },
            ProviderError::HttpStatus {
                status: 400,
                body: "bad".to_string(),
                retry_after: None,
                retryable: None,
            },
            ProviderError::HttpStatus {
                status: 402,
                body: "credits".to_string(),
                retry_after: None,
                retryable: None,
            },
        ];
        for error in terminal {
            assert!(!error.is_retryable(), "{error:?}");
            assert!(error.retry_delay(1).is_none());
        }
        let hinted_retry = ProviderError::HttpStatus {
            status: 400,
            body: "retry".to_string(),
            retry_after: None,
            retryable: Some(true),
        };
        assert!(hinted_retry.is_retryable());
        assert!(hinted_retry.retry_delay(1).is_some());
        let hinted_terminal = ProviderError::HttpStatus {
            status: 429,
            body: "stop".to_string(),
            retry_after: None,
            retryable: Some(false),
        };
        assert!(!hinted_terminal.is_retryable());
        assert!(hinted_terminal.retry_delay(1).is_none());
    }

    #[test]
    fn retry_hint_reads_x_should_retry_header() {
        use reqwest::header::HeaderMap;
        let mut headers = HeaderMap::new();
        assert_eq!(retry_hint_from_headers(&headers), None);
        headers.insert("x-should-retry", "false".parse().unwrap());
        assert_eq!(retry_hint_from_headers(&headers), Some(false));
        headers.insert("x-should-retry", "true".parse().unwrap());
        assert_eq!(retry_hint_from_headers(&headers), Some(true));
        headers.insert("x-should-retry", "maybe".parse().unwrap());
        assert_eq!(retry_hint_from_headers(&headers), None);
    }

    #[tokio::test]
    async fn x_should_retry_false_returns_first_failed_response_without_retry() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let attempts = std::sync::Arc::new(AtomicUsize::new(0));
        let seen = attempts.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                seen.fetch_add(1, Ordering::SeqCst);
                let mut buffer = [0u8; 4096];
                let _ = socket.read(&mut buffer).await;
                let body =
                    r#"{"error":{"message":"fixture rate limit","type":"rate_limit_error"}}"#;
                let response = format!(
                    "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nx-should-retry: false\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let client = reqwest::Client::new();
        let config = ProviderConfig {
            mode: "openai".to_string(),
            base_url: format!("http://{address}/v1"),
            api_key: "test".to_string(),
            model: "gpt-5".to_string(),
        };
        let endpoint = format!("http://{address}/v1/chat/completions");
        let mut body = json!({"model": "gpt-5", "messages": [], "stream": true});
        let headers = vec![("content-type", "application/json".to_string())];
        let error = send_provider_request(
            &client,
            ProviderProtocol::OpenAiChat,
            &config,
            &endpoint,
            &headers,
            &mut body,
            &mut None,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 1, "{error:?}");
        match error {
            ProviderError::HttpStatus {
                status: 429,
                retryable,
                ..
            } => {
                assert_eq!(retryable, Some(false));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn malformed_sse_chunks_are_retryable() {
        let error = parse_sse_data("{not json").unwrap_err();
        assert!(error.is_retryable(), "{error:?}");
    }

    #[test]
    fn content_filter_is_a_retryable_stream_failure() {
        let error =
            parse_sse_data(r#"{"choices":[{"delta":{},"finish_reason":"content_filter"}]}"#)
                .unwrap_err();
        assert!(error.is_content_filter(), "{error:?}");
        assert!(error.is_retryable());
        // The message keeps the Codex classification prefix.
        assert!(
            error
                .to_string()
                .contains("stream disconnected before completion"),
            "{error}"
        );
    }

    #[test]
    fn usage_limit_bodies_are_terminal() {
        assert!(is_usage_limit_body(
            r#"{"error":{"type":"usage_limit_reached","message":"You have no credits"}}"#
        ));
        assert!(is_usage_limit_body(
            r#"{"error":{"code":"insufficient_quota","message":"quota"}}"#
        ));
        assert!(is_usage_limit_body(
            r#"{"error":[{"code":"insufficient_quota"}]}"#
        ));
        assert!(is_usage_limit_body("credit_balance_exhausted"));
        assert!(!is_usage_limit_body(
            r#"{"error":{"type":"rate_limit_exceeded","message":"slow down"}}"#
        ));
        let message = usage_limit_message(429, r#"{"error":{"message":"out of credits"}}"#, None);
        assert!(message.contains("out of credits"), "{message}");
        assert!(message.contains("Retrying will not help"), "{message}");
        assert!(message.contains("Try again later"), "{message}");
    }

    #[test]
    fn usage_limit_message_prints_the_advertised_reset() {
        // `resets_in` is relative; the printed time is still local and the
        // Codex-style suffix is present.
        let message = usage_limit_message(
            429,
            r#"{"error":{"message":"quota","resets_in":3600}}"#,
            None,
        );
        assert!(message.contains("Try again at "), "{message}");
        // Epoch seconds and RFC 3339 both parse.
        assert!(usage_reset_at(r#"{"resets_at":4102444800}"#).is_some());
        assert!(usage_reset_at(r#"{"error":{"resets_at":"2099-01-01T00:00:00Z"}}"#).is_some());
        assert!(usage_reset_at(r#"{"error":{"message":"none"}}"#).is_none());
    }

    #[test]
    fn retry_after_header_parses_seconds_without_clamping() {
        let three = RetryAfter::from_header("3").expect("3s advice");
        assert!((2..=3).contains(&three.remaining().as_secs()));
        // Codex honors long server deadlines; the old 60s clamp is gone.
        let long = RetryAfter::from_header("120").expect("120s advice");
        assert!((115..=120).contains(&long.remaining().as_secs()));
        let five_minutes = RetryAfter::from_header("300").expect("advice");
        let remaining = five_minutes.remaining().as_secs();
        assert!((290..=300).contains(&remaining), "{remaining}");
    }

    #[test]
    fn retry_after_http_date_is_honored() {
        let when = std::time::SystemTime::now() + std::time::Duration::from_secs(45);
        let header = httpdate::fmt_http_date(when);
        let advice = RetryAfter::from_header(&header).expect("http date");
        assert!(
            (40..=45).contains(&advice.remaining().as_secs()),
            "expected ~45s, got {:?}",
            advice.remaining()
        );
    }

    #[test]
    fn retry_after_body_uses_explicit_units_without_caps() {
        // Milliseconds are explicit; a long ask is preserved.
        let body = r#"{"error":{"message":"slow down","retry_after_ms":900000}}"#;
        let advice = RetryAfter::from_body(body).expect("ms advice");
        assert!(advice.remaining().as_secs() >= 890);
        // Bare `retry_after` follows the OpenAI seconds convention.
        let advice = RetryAfter::from_body(r#"{"retry_after":300}"#).expect("seconds advice");
        assert!((295..=300).contains(&advice.remaining().as_secs()));
        // Ambiguous strings are not guessed.
        assert!(RetryAfter::from_body(r#"{"retry_after":"5"}"#).is_none());
    }

    #[test]
    fn stream_error_frame_carries_retry_advice() {
        let error = parse_sse_data(r#"{"error":{"message":"overloaded","retry_after_ms":120000}}"#)
            .unwrap_err();
        let delay = error.retry_delay(1).expect("advised delay");
        assert!(delay.as_secs() >= 110, "{delay:?}");
    }

    #[test]
    fn retry_after_deadline_survives_error_construction() {
        let advice = RetryAfter::from_delay(std::time::Duration::from_secs(90));
        let error = ProviderError::HttpStatus {
            status: 429,
            body: "rate limited".to_string(),
            retry_after: advice,
            retryable: None,
        };
        let delay = error.retry_delay(1).expect("retry delay");
        assert!(delay.as_secs() >= 85, "{delay:?}");
    }

    #[test]
    fn finish_reason_error_is_a_retryable_stream_failure() {
        let error =
            parse_sse_data(r#"{"choices":[{"delta":{},"finish_reason":"error"}]}"#).unwrap_err();
        assert!(matches!(error, ProviderError::Stream { .. }), "{error:?}");
        assert!(error.is_retryable());
    }

    #[test]
    fn backoff_grows_with_attempt() {
        let first = backoff_delay(1);
        let third = backoff_delay(3);
        assert!(third > first);
        assert!(first.as_millis() >= 180 && first.as_millis() <= 220);
    }

    #[test]
    fn circuit_opens_after_repeated_failures_and_resets_on_success() {
        let key = "test-circuit|http://primary|model";
        record_success(key);
        assert!(!circuit_open(key));
        for _ in 0..CIRCUIT_THRESHOLD {
            record_failure(key);
        }
        assert!(circuit_open(key));
        record_success(key);
        assert!(!circuit_open(key));
    }

    fn execute_tool() -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "execute",
                "description": "desc",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "code": {"type": "string"},
                        "timeout": {
                            "type": "integer",
                            "maximum": 9_007_199_254_740_991u64,
                            "exclusiveMinimum": 0,
                            "description": "Optional time in milliseconds to wait for the script before moving it to the background (default 120000). The script keeps running in the background after that; it is never stopped. With `background: true` the call returns immediately instead."
                        },
                        "background": {
                            "type": "boolean",
                            "description": "Run the script in the background and return immediately with its job ID (useful for long-running work). You will be notified when it completes. DO NOT poll for completion."
                        }
                    },
                    "required": ["code"],
                    "additionalProperties": true
                }
            }
        })
    }

    fn execute_custom() -> FreeformCustom {
        FreeformCustom {
            field: "code".to_string(),
            options: true,
        }
    }

    fn execute_customs() -> std::collections::HashMap<String, FreeformCustom> {
        std::collections::HashMap::from([("execute".to_string(), execute_custom())])
    }

    #[test]
    fn freeform_tool_wire_matches_opencode_source() {
        let fixture: Value =
            serde_json::from_str(include_str!("../testdata/opencode_freeform_sequence.json"))
                .unwrap();
        for case in fixture["tools"].as_array().unwrap() {
            let formats = case["formats"]
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value.as_str().unwrap().to_string())
                .collect::<Vec<_>>();
            let tools = case["tools"].as_array().unwrap().clone();
            let (converted, customs) = freeform_tools(&tools, &formats);
            assert_eq!(
                Value::Array(converted),
                case["expected"],
                "tools {}",
                case["name"]
            );
            let custom_names = case["expected"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|tool| tool["type"] == "custom")
                .map(|tool| tool["custom"]["name"].as_str().unwrap().to_string())
                .collect::<Vec<_>>();
            assert_eq!(
                customs
                    .keys()
                    .cloned()
                    .collect::<std::collections::BTreeSet<_>>(),
                custom_names.into_iter().collect(),
                "custom map {}",
                case["name"]
            );
        }
    }

    #[test]
    fn freeform_execute_matches_opencode_wire() {
        let full = serde_json::from_str::<Value>(include_str!(
            "../testdata/opencode_freeform_execute.json"
        ))
        .unwrap();
        assert_eq!(
            freeform_execute(&execute_tool(), &["text".into(), "lark".into()]),
            Some(full.clone())
        );
        // A lark-only model does not accept `execute`'s `text` freeform.
        assert_eq!(freeform_execute(&execute_tool(), &["lark".into()]), None);
        // Text-only models get the options line as unconstrained text, not a
        // Lark grammar.
        let mut text_full = full.clone();
        text_full["custom"]["format"] = json!({"type": "text"});
        assert_eq!(
            freeform_execute(&execute_tool(), &["text".into()]),
            Some(text_full)
        );

        let text = serde_json::from_str::<Value>(include_str!(
            "../testdata/opencode_freeform_execute_text.json"
        ))
        .unwrap();
        let mut simple = execute_tool();
        simple["function"]["parameters"] = json!({"type": "object", "properties": {"code": {"type": "string"}}, "required": ["code"]});
        assert_eq!(freeform_execute(&simple, &["text".into()]), Some(text));
    }

    fn apply_patch_tool() -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "apply_patch",
                "description": "Apply a unified patch.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "input": {
                            "type": "string",
                            "description": "Patch text. Start with *** Begin Patch and end with *** End Patch."
                        }
                    },
                    "required": ["input"]
                }
            }
        })
    }

    fn patch_custom() -> FreeformCustom {
        FreeformCustom {
            field: "input".to_string(),
            options: false,
        }
    }

    #[tokio::test]
    async fn request_body_uses_upstream_effective_tool_names_and_visibility() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Value::Null));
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
                let text = String::from_utf8_lossy(&buffer[..position]);
                let length = text
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if buffer.len() >= position + separator.len() + length {
                    let body =
                        &buffer[position + separator.len()..position + separator.len() + length];
                    *seen.lock().unwrap() = serde_json::from_slice(body).unwrap();
                    break;
                }
            }
            let events = "data: [DONE]\n\n";
            let mut response = Vec::new();
            response.extend_from_slice(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n");
            response
                .extend_from_slice(format!("Content-Length: {}\r\n\r\n", events.len()).as_bytes());
            response.extend_from_slice(events.as_bytes());
            let _ = socket.write_all(&response).await;
        });

        let provider = Provider::new(ProviderConfig {
            mode: "opencode".to_string(),
            base_url: format!("http://{address}"),
            api_key: "test".to_string(),
            model: "gpt-5-codex".to_string(),
        })
        .unwrap();
        let tools = vec![
            apply_patch_tool(),
            json!({"type":"function","function":{"name":"edit","description":"edit","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}}}),
            json!({"type":"function","function":{"name":"write","description":"write","parameters":{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}}}),
            json!({"type":"function","function":{"name":"read","description":"read","parameters":{"type":"object","properties":{"file_path":{"type":"string"}},"required":["file_path"]}}}),
            json!({"type":"function","function":{"name":"opencode.session.rename","description":"rename","parameters":{"type":"object"}}}),
            json!({"type":"function","function":{"name":"ask_user_question","description":"ask","parameters":{"type":"object"}}}),
        ];
        let mut stream = provider
            .stream_chat(&[ChatMessage::user("hi")], &tools, 0.0)
            .await
            .unwrap();
        let _ = stream.next().await;
        let body = captured.lock().unwrap().clone();
        let names: Vec<&str> = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec!["patch", "read", "opencode_session_rename", "question"]
        );
        assert_eq!(
            body["tools"][0]["function"]["parameters"]["required"],
            json!(["patchText"])
        );
        assert_eq!(
            body["tools"][1]["function"]["parameters"]["required"],
            json!(["path"])
        );
    }

    #[test]
    fn projected_patch_freeform_uses_upstream_name_and_patchtext_field() {
        let internal = vec![apply_patch_tool()];
        let projected = stark_contract::model_tool::project_specs(&internal, "gpt-5-codex");
        assert_eq!(projected[0]["function"]["name"], json!("patch"));
        assert_eq!(
            projected[0]["function"]["parameters"]["required"],
            json!(["patchText"])
        );
        let (converted, customs) = freeform_tools(&projected, &["text".into(), "lark".into()]);
        assert!(customs.contains_key("patch"), "{:?}", customs.keys());
        assert_eq!(customs["patch"].field, "patchText");
        assert!(!customs.contains_key("apply_patch"));
        assert_eq!(converted[0]["type"], json!("custom"));
        assert_eq!(converted[0]["custom"]["name"], json!("patch"));
        assert_eq!(
            converted[0]["custom"]["format"]["grammar"]["definition"],
            json!(patch_grammar())
        );
    }

    #[test]
    fn apply_patch_uses_opencode_patch_grammar() {
        let tools = vec![execute_tool(), apply_patch_tool()];
        let (converted, customs) = freeform_tools(&tools, &["text".into(), "lark".into()]);
        assert!(customs.contains_key("execute"));
        assert!(customs.contains_key("apply_patch"));
        let patch = converted
            .iter()
            .find(|tool| tool["custom"]["name"] == "apply_patch")
            .expect("patch custom tool");
        assert_eq!(patch["type"], json!("custom"));
        assert_eq!(
            patch["custom"]["description"],
            json!("Apply a unified patch.")
        );
        assert_eq!(patch["custom"]["format"]["type"], json!("grammar"));
        let grammar = patch_grammar();
        assert_eq!(
            patch["custom"]["format"]["grammar"]["definition"],
            json!(grammar)
        );
        assert_eq!(
            patch["custom"]["format"]["grammar"]["syntax"],
            json!("lark")
        );
        assert!(!grammar.contains("// @options:"));
        assert!(grammar.starts_with("start: begin_patch hunk+ end_patch\n"));
        assert!(grammar.ends_with("%import common.LF\n"));

        // Lark-only models accept the patch tool but not text freeform execute.
        let (converted, customs) = freeform_tools(&tools, &["lark".into()]);
        assert!(!customs.contains_key("execute"));
        assert!(customs.contains_key("apply_patch"));
        assert_eq!(converted[0]["type"], json!("function"));
        assert_eq!(converted[1]["type"], json!("custom"));

        // Text-only models keep the patch JSON tool.
        let (converted, customs) = freeform_tools(&tools, &["text".into()]);
        assert!(customs.contains_key("execute"));
        assert!(!customs.contains_key("apply_patch"));
        assert_eq!(converted[1]["type"], json!("function"));
    }

    #[test]
    fn apply_patch_replay_and_stream_use_the_input_field() {
        assert_eq!(
            freeform_raw(
                &json!({"input": "*** Begin Patch\n*** End Patch"}),
                None,
                &patch_custom()
            ),
            "*** Begin Patch\n*** End Patch"
        );
        let messages = vec![ChatMessage::assistant_tool_calls(
            None,
            vec![ToolCall::function(
                "call_1",
                "apply_patch",
                r#"{"input":"*** Begin Patch\n*** End Patch"}"#,
            )],
        )];
        let customs =
            std::collections::HashMap::from([("apply_patch".to_string(), patch_custom())]);
        let value = freeform_messages(&messages, &customs).unwrap();
        assert_eq!(
            value[0]["tool_calls"][0],
            json!({
                "id": "call_1",
                "type": "custom",
                "custom": {
                    "name": "apply_patch",
                    "input": "*** Begin Patch\n*** End Patch"
                }
            })
        );
    }

    #[tokio::test]
    async fn apply_patch_stream_fragments_use_the_input_field() {
        let events = vec![
            Ok(ProviderEvent::CustomTool {
                index: 0,
                id: Some("c1".to_string()),
                name: Some("apply_patch".to_string()),
                input: Some(
                    "*** Begin Patch
"
                    .to_string(),
                ),
            }),
            Ok(ProviderEvent::CustomTool {
                index: 0,
                id: None,
                name: None,
                input: Some("*** End Patch".to_string()),
            }),
            Ok(ProviderEvent::Done {
                finish_reason: Some("tool_calls".to_string()),
            }),
        ];
        let customs =
            std::collections::HashMap::from([("apply_patch".to_string(), patch_custom())]);
        let mut stream = freeform_stream(Box::pin(futures_util::stream::iter(events)), customs);
        let mut fragments = String::new();
        let mut final_call = None;
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                ProviderEvent::ToolCall {
                    arguments: Some(fragment),
                    ..
                } => fragments.push_str(&fragment),
                ProviderEvent::ToolCallFinal {
                    arguments, header, ..
                } => final_call = Some((arguments, header)),
                ProviderEvent::Done { .. } => break,
                _ => {}
            }
        }
        assert_eq!(fragments, "{\"input\":\"*** Begin Patch\\n*** End Patch\"}");
        assert_eq!(
            final_call,
            Some((
                "{\"input\":\"*** Begin Patch\\n*** End Patch\"}".to_string(),
                None
            ))
        );
    }

    #[test]
    fn freeform_arguments_and_replay_match_opencode() {
        assert_eq!(
            freeform_parse(
                "// @options: {\"timeout\": 1}
code",
                true,
                "code"
            )
            .0,
            json!({"timeout": 1, "code": "code"}).to_string()
        );
        assert_eq!(
            freeform_parse("plain code", false, "code").0,
            json!({"code": "plain code"}).to_string()
        );
        // OpenCode keeps malformed options text raw so JSON parsing rejects it.
        assert_eq!(
            freeform_parse(
                "// @options: {timeout: 1}
x",
                true,
                "code"
            ),
            (
                "// @options: {timeout: 1}
x"
                .to_string(),
                None
            )
        );
        assert_eq!(
            freeform_parse("// @options: {\"timeout\": 1}", true, "code").0,
            json!({"code": "// @options: {\"timeout\": 1}"}).to_string()
        );
        // An undeclared custom tool falls back to the `input` field.
        assert_eq!(
            freeform_parse("raw", false, "input").0,
            json!({"input": "raw"}).to_string()
        );
        assert_eq!(
            freeform_raw(
                &json!({"code": "x", "timeout": 1, "background": true}),
                None,
                &execute_custom()
            ),
            "// @options: {\"timeout\":1,\"background\":true}
x"
        );
        assert_eq!(
            freeform_raw(&json!({"code": "x"}), None, &execute_custom()),
            "x"
        );
        let exact = "// @options: { \"background\" : true, \"timeout\": 2}";
        let input = json!({"code": "x", "timeout": 2, "background": true});
        assert_eq!(
            freeform_raw(&input, Some(exact), &execute_custom()),
            format!(
                "{exact}
x"
            )
        );
        assert_eq!(
            freeform_raw(
                &json!({"code": "x", "timeout": 3, "background": true}),
                Some(exact),
                &execute_custom()
            ),
            "// @options: {\"timeout\":3,\"background\":true}
x"
        );

        let messages = vec![ChatMessage::assistant_tool_calls(
            None,
            vec![ToolCall::function(
                "call_1",
                "execute",
                r#"{"code":"x","timeout":1,"background":true}"#,
            )],
        )];
        let value = freeform_messages(&messages, &execute_customs()).unwrap();
        let expected_input = "// @options: {\"timeout\":1,\"background\":true}
"
        .to_string()
            + "x";
        assert_eq!(
            value[0]["tool_calls"][0],
            json!({
                "id": "call_1",
                "type": "custom",
                "custom": {
                    "name": "execute",
                    "input": expected_input
                }
            })
        );
    }

    #[test]
    fn custom_tool_deltas_parse() {
        let events = parse_sse_data(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"custom","custom":{"name":"execute","input":"let x"}}]}}]}"#,
        )
        .unwrap();
        assert!(matches!(
            &events[0],
            ProviderEvent::CustomTool { index: 0, id: Some(id), name: Some(name), input: Some(input) }
                if id == "c1" && name == "execute" && input == "let x"
        ));
    }

    #[tokio::test]
    async fn freeform_stream_rebuilds_json_arguments() {
        let events = vec![
            Ok(ProviderEvent::CustomTool {
                index: 0,
                id: Some("c1".to_string()),
                name: Some("execute".to_string()),
                input: Some("let ".to_string()),
            }),
            Ok(ProviderEvent::CustomTool {
                index: 0,
                id: None,
                name: None,
                input: Some("x = 1".to_string()),
            }),
            Ok(ProviderEvent::Done {
                finish_reason: Some("tool_calls".to_string()),
            }),
        ];
        let mut stream = freeform_stream(
            Box::pin(futures_util::stream::iter(events)),
            execute_customs(),
        );
        let first = stream.next().await.unwrap().unwrap();
        assert!(matches!(
            first,
            ProviderEvent::ToolCall { index: 0, arguments: Some(arguments), ..}
                if arguments == "{\"code\":\"let "
        ));
        let second = stream.next().await.unwrap().unwrap();
        assert!(matches!(
            second,
            ProviderEvent::ToolCall { index: 0, arguments: Some(arguments), ..}
                if arguments == "x = 1"
        ));
        let close = stream.next().await.unwrap().unwrap();
        assert!(matches!(
            close,
            ProviderEvent::ToolCall { index: 0, arguments: Some(arguments), ..}
                if arguments == "\"}"
        ));
        let final_call = stream.next().await.unwrap().unwrap();
        assert!(matches!(
            final_call,
            ProviderEvent::ToolCallFinal { index: 0, arguments, header: None, ..}
                if arguments == r#"{"code":"let x = 1"}"#
        ));
        assert!(matches!(
            stream.next().await.unwrap().unwrap(),
            ProviderEvent::Done { .. }
        ));
    }

    #[tokio::test]
    async fn freeform_stream_keeps_the_exact_options_header() {
        let header = "// @options: { \"timeout\" : 1}";
        let raw = format!(
            "{header}
x"
        );
        let events = vec![
            Ok(ProviderEvent::CustomTool {
                index: 0,
                id: Some("c1".to_string()),
                name: Some("execute".to_string()),
                input: Some(raw),
            }),
            Ok(ProviderEvent::Done {
                finish_reason: Some("tool_calls".to_string()),
            }),
        ];
        let mut stream = freeform_stream(
            Box::pin(futures_util::stream::iter(events)),
            execute_customs(),
        );
        let _opening = stream.next().await.unwrap().unwrap();
        let _close = stream.next().await.unwrap().unwrap();
        let final_call = stream.next().await.unwrap().unwrap();
        match final_call {
            ProviderEvent::ToolCallFinal {
                index: 0,
                arguments,
                header: Some(saved),
                ..
            } => {
                assert_eq!(arguments, r#"{"timeout":1,"code":"x"}"#);
                assert_eq!(saved, header);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn textless_tool_turn_serializes_content_null() {
        let message = ChatMessage::assistant_tool_calls(
            None,
            vec![ToolCall::function("c1", "read", r#"{"file_path":"a"}"#)],
        );
        let value = serde_json::to_value(&message).unwrap();
        assert_eq!(value["content"], Value::Null);
        assert_eq!(value["role"], json!("assistant"));
        let text = ChatMessage::assistant("thinking");
        assert_eq!(
            serde_json::to_value(&text).unwrap()["content"],
            json!("thinking")
        );
    }

    #[test]
    fn reasoning_replays_as_openai_chat_reasoning_content() {
        let message = ChatMessage::assistant("answer").with_reasoning(vec![
            ReasoningPart::new("think "),
            ReasoningPart::new("more"),
        ]);
        let value = serde_json::to_value(&message).unwrap();
        assert_eq!(value["role"], json!("assistant"));
        assert_eq!(value["content"], json!("answer"));
        assert_eq!(value["reasoning_content"], json!("think more"));

        let only = ChatMessage::assistant("").with_reasoning(vec![ReasoningPart::new("plan")]);
        let value = serde_json::to_value(&only).unwrap();
        assert_eq!(value["content"], json!(""));
        assert_eq!(value["reasoning_content"], json!("plan"));
    }

    #[test]
    fn replayed_function_arguments_match_opencode_encode_json() {
        let fixture: Value =
            serde_json::from_str(include_str!("../testdata/opencode_freeform_sequence.json"))
                .unwrap();
        for case in fixture["json"].as_array().unwrap() {
            let parsed = serde_json::from_str::<Value>(case["raw"].as_str().unwrap()).unwrap();
            assert_eq!(
                js_json(&parsed),
                case["normalized"].as_str().unwrap(),
                "json {}",
                case["raw"]
            );
        }

        let mut messages = json!([
            {"role": "system", "content": "base"},
            {"role": "assistant", "tool_calls": [
                {"id": "c1", "type": "function", "function": {
                    "name": "read", "arguments": "{\"file_path\":\"a.txt\", \"limit\": 2}"
                }},
                {"id": "c2", "type": "custom", "custom": {"name": "execute", "input": "x"}}
            ]},
            {"role": "assistant", "tool_calls": [
                {"id": "c3", "type": "function", "function": {
                    "name": "read", "arguments": "{not json"
                }}
            ]}
        ]);
        normalize_function_arguments(&mut messages);
        assert_eq!(
            messages[1]["tool_calls"][0]["function"]["arguments"],
            json!("{\"file_path\":\"a.txt\",\"limit\":2}")
        );
        assert_eq!(messages[1]["tool_calls"][1]["custom"]["input"], json!("x"));
        assert_eq!(
            messages[2]["tool_calls"][0]["function"]["arguments"],
            json!("{not json")
        );
    }

    #[test]
    fn freeform_parse_and_replay_match_opencode_source() {
        let fixture: Value =
            serde_json::from_str(include_str!("../testdata/opencode_freeform_sequence.json"))
                .unwrap();
        for case in fixture["parse"].as_array().unwrap() {
            let raw = case["raw"].as_str().unwrap();
            let (options, field) = match case["custom"].as_str().unwrap() {
                "full" => (true, "code"),
                "plain" => (false, "code"),
                _ => (false, "input"),
            };
            let (arguments, header) = freeform_parse(raw, options, field);
            assert_eq!(
                arguments,
                case["input"].as_str().unwrap(),
                "parse {}",
                case["name"]
            );
            assert_eq!(
                header.as_deref(),
                case["header"].as_str(),
                "parse header {}",
                case["name"]
            );
        }
        for case in fixture["replay"].as_array().unwrap() {
            let raw = freeform_raw(&case["input"], case["header"].as_str(), &execute_custom());
            assert_eq!(
                raw,
                case["raw"].as_str().unwrap(),
                "replay {}",
                case["name"]
            );
        }
    }

    #[tokio::test]
    async fn freeform_stream_fragments_match_opencode_source() {
        let fixture: Value =
            serde_json::from_str(include_str!("../testdata/opencode_freeform_sequence.json"))
                .unwrap();
        for case in fixture["stream"].as_array().unwrap() {
            let chunks = case["chunks"].as_array().unwrap();
            let mut events = Vec::new();
            for (index, chunk) in chunks.iter().enumerate() {
                events.push(Ok(ProviderEvent::CustomTool {
                    index: 0,
                    id: (index == 0).then(|| "c1".to_string()),
                    name: (index == 0).then(|| "execute".to_string()),
                    input: Some(chunk.as_str().unwrap().to_string()),
                }));
            }
            events.push(Ok(ProviderEvent::Done {
                finish_reason: Some("tool_calls".to_string()),
            }));
            let mut stream = freeform_stream(
                Box::pin(futures_util::stream::iter(events)),
                execute_customs(),
            );
            let mut fragments = Vec::new();
            while let Some(event) = stream.next().await {
                match event.unwrap() {
                    ProviderEvent::ToolCall {
                        arguments: Some(fragment),
                        ..
                    } => fragments.push(fragment),
                    ProviderEvent::Done { .. } => break,
                    _ => {}
                }
            }
            let expected = case["fragments"]
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value.as_str().unwrap().to_string())
                .collect::<Vec<_>>();
            assert_eq!(fragments, expected, "stream {}", case["name"]);
        }
    }

    #[test]
    fn system_update_wrapping_matches_opencode_source() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../stark-tools/src/codemode/testdata/opencode_instruction_sequence.json"
        ))
        .unwrap();
        let mut checked = 0;
        for scenario in fixture["scenarios"].as_array().unwrap() {
            for step in scenario["steps"].as_array().unwrap() {
                let Some(update) = step["update"].as_str() else {
                    continue;
                };
                assert_eq!(
                    wrap_system_update(update),
                    step["wrapped"].as_str().unwrap(),
                    "{}",
                    scenario["name"]
                );
                checked += 1;
            }
        }
        assert!(checked >= 6, "checked {checked} updates");
    }

    #[test]
    fn chronological_system_updates_match_opencode_lowering() {
        let messages = vec![
            ChatMessage::system("base"),
            ChatMessage::user("first"),
            ChatMessage::system("use <x> & y"),
            ChatMessage::assistant("ok"),
            ChatMessage::system("second"),
        ];
        let mut value = serde_json::to_value(&messages).unwrap();
        lower_system_updates(&mut value);
        assert_eq!(
            value,
            json!([
                {"role": "system", "content": "base"},
                {"role": "user", "content": "first\n<system-update>\nuse &lt;x&gt; &amp; y\n</system-update>"},
                {"role": "assistant", "content": "ok"},
                {"role": "user", "content": "<system-update>\nsecond\n</system-update>"}
            ])
        );
    }

    #[test]
    fn system_updates_append_to_user_content_parts() {
        let messages = vec![
            ChatMessage::system("base"),
            ChatMessage::user_with_images(
                "look",
                vec![ImagePart {
                    url: "data:image/png;base64,AA==".to_string(),
                    note: String::new(),
                    mime_type: None,
                    native: None,
                }],
            ),
            ChatMessage::system("catalog changed"),
            ChatMessage::user("next"),
        ];
        let mut value = serde_json::to_value(&messages).unwrap();
        lower_system_updates(&mut value);
        let content = value[1]["content"].as_array().expect("parts");
        assert_eq!(content[0], json!({"type": "text", "text": "look"}));
        assert_eq!(content[1]["type"], json!("image_url"));
        assert_eq!(
            content[2],
            json!({"type": "text", "text": "<system-update>\ncatalog changed\n</system-update>"})
        );
        assert_eq!(value[2], json!({"role": "user", "content": "next"}));
    }

    #[tokio::test]
    async fn freeform_request_and_stream_round_trip() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(serde_json::Value::Null));
        let seen = captured.clone();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let read = socket.read(&mut chunk).await.unwrap();
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
                let separator = [13u8, 10u8, 13, 10];
                let Some(position) = buffer
                    .windows(separator.len())
                    .position(|window| window == separator)
                else {
                    continue;
                };
                let text = String::from_utf8_lossy(&buffer[..position]);
                let length = text
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if buffer.len() >= position + separator.len() + length {
                    let body = &buffer[position + separator.len()..];
                    if let Ok(value) = serde_json::from_slice(body) {
                        *seen.lock().unwrap() = value;
                    }
                    break;
                }
            }
            let blank = String::from_utf8(vec![10, 10]).unwrap();
            let events = [
                r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"custom","custom":{"name":"execute","input":"let "}}]}}]}"#,
                r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"custom":{"input":"x = 1"}}]}}]}"#,
                r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
                "data: [DONE]",
                "",
            ]
            .join(&blank);
            let mut response = Vec::new();
            response.extend_from_slice(b"HTTP/1.1 200 OK");
            response.extend_from_slice(&[13, 10]);
            response.extend_from_slice(b"Content-Type: text/event-stream");
            response.extend_from_slice(&[13, 10]);
            response.extend_from_slice(format!("Content-Length: {}", events.len()).as_bytes());
            response.extend_from_slice(&[13, 10]);
            response.extend_from_slice(b"Connection: close");
            response.extend_from_slice(&[13, 10, 13, 10]);
            response.extend_from_slice(events.as_bytes());
            let _ = socket.write_all(&response).await;
        });

        let provider = Provider::new(ProviderConfig {
            mode: "opencode".to_string(),
            base_url: format!("http://{address}"),
            api_key: "test".to_string(),
            model: "mock".to_string(),
        })
        .unwrap()
        .with_freeform(vec!["text".to_string(), "lark".to_string()]);
        let messages = vec![
            ChatMessage::assistant_tool_calls(
                None,
                vec![
                    ToolCall::function("c0", "execute", r#"{"code":"old","timeout":1}"#)
                        .with_custom_header(Some("// @options: { \"timeout\" : 1}")),
                ],
            ),
            ChatMessage::tool("c0", "done"),
            ChatMessage::user("run it"),
        ];
        let mut stream = provider
            .stream_chat(&messages, &[execute_tool()], 0.0)
            .await
            .unwrap();
        let mut fragments = String::new();
        let mut final_call = None;
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                ProviderEvent::ToolCall {
                    arguments: Some(arguments),
                    ..
                } => fragments.push_str(&arguments),
                ProviderEvent::ToolCallFinal {
                    arguments, header, ..
                } => final_call = Some((arguments, header)),
                ProviderEvent::Done { .. } => break,
                _ => {}
            }
        }
        assert_eq!(fragments, r#"{"code":"let x = 1"}"#);
        assert_eq!(
            final_call,
            Some((r#"{"code":"let x = 1"}"#.to_string(), None))
        );

        let body = captured.lock().unwrap().clone();
        assert!(body.get("tool_choice").is_none());
        assert!(body.get("max_tokens").is_none());
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
        assert_eq!(body["temperature"], json!(0.0));
        assert_eq!(body["messages"][0]["content"], Value::Null);
        assert_eq!(body["tools"][0]["type"], json!("custom"));
        assert_eq!(body["tools"][0]["custom"]["name"], json!("execute"));
        assert_eq!(
            body["tools"][0]["custom"]["format"]["type"],
            json!("grammar")
        );
        assert_eq!(
            body["messages"][0]["tool_calls"][0]["type"],
            json!("custom")
        );
        assert_eq!(
            body["messages"][0]["tool_calls"][0]["custom"]["input"],
            json!("// @options: { \"timeout\" : 1}\nold")
        );
        assert_eq!(body["messages"][2]["content"], json!("run it"));
    }

    #[test]
    fn provider_keeps_a_fallback_config() {
        let primary = Provider::new(ProviderConfig {
            mode: "opencode".to_string(),
            base_url: "https://primary.example/v1".to_string(),
            api_key: "primary".to_string(),
            model: "primary-model".to_string(),
        })
        .unwrap()
        .with_fallback(ProviderConfig {
            mode: "openrouter".to_string(),
            base_url: "https://fallback.example/v1".to_string(),
            api_key: "fallback".to_string(),
            model: "fallback-model".to_string(),
        });
        assert_eq!(primary.config().model, "primary-model");
        assert_eq!(
            primary.fallback().map(|config| config.model.as_str()),
            Some("fallback-model")
        );
    }

    fn read_tool() -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "read",
                "description": "Read a file",
                "parameters": {"type": "object", "properties": {}},
            },
        })
    }

    fn chat_session<'a>(
        affinity: &'a str,
        effort: Option<&'a str>,
        verbosity: Option<&'a str>,
        native: Option<&'a Value>,
        cache_ttl: Option<&'a str>,
    ) -> ProviderSession<'a> {
        ProviderSession {
            session_id: "session-id",
            affinity,
            reasoning_effort: effort,
            max_tokens: None,
            text_verbosity: verbosity,
            native,
            cache_ttl,
        }
    }

    #[test]
    fn openai_chat_maps_native_options_and_store_capability() {
        let config = ProviderConfig {
            mode: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            api_key: "test".to_string(),
            model: "gpt-5-nano".to_string(),
        };
        let native = json!({
            "store": true,
            "reasoningEffort": "max",
            "serviceTier": "flex",
            "textVerbosity": "low",
            "parallelToolCalls": false,
            "metadata": {"source": "test"},
            "safetyIdentifier": "user-hash",
            "topLogprobs": 25
        });
        let mut body = json!({"model": "gpt-5-nano"});
        apply_openai_chat_options(
            &mut body,
            &config,
            true,
            Some(chat_session(
                "session_123",
                Some("high"),
                Some("medium"),
                Some(&native),
                None,
            )),
        )
        .unwrap();
        assert_eq!(body["store"], json!(true));
        assert_eq!(body["prompt_cache_key"], json!("session_123"));
        assert_eq!(body["reasoning_effort"], json!("max"));
        assert_eq!(body["service_tier"], json!("flex"));
        assert_eq!(body["verbosity"], json!("low"));
        assert_eq!(body["parallel_tool_calls"], json!(false));
        assert_eq!(body["metadata"], json!({"source": "test"}));
        assert_eq!(body["safety_identifier"], json!("user-hash"));
        assert!(body.get("top_logprobs").is_none());
        assert!(body.get("text").is_none());

        let generation_native = json!({
            "topP": 0.8,
            "frequencyPenalty": 0.25,
            "presencePenalty": -0.25,
            "seed": 42,
            "stop": ["STOP", "END"],
            "toolChoice": {"type": "tool", "name": "read"},
        });
        let mut body = json!({});
        apply_openai_chat_options(
            &mut body,
            &config,
            true,
            Some(chat_session(
                "session_123",
                None,
                None,
                Some(&generation_native),
                None,
            )),
        )
        .unwrap();
        assert_eq!(body["top_p"], json!(0.8));
        assert_eq!(body["frequency_penalty"], json!(0.25));
        assert_eq!(body["presence_penalty"], json!(-0.25));
        assert_eq!(body["seed"], json!(42));
        assert_eq!(body["stop"], json!(["STOP", "END"]));
        assert_eq!(
            body["tool_choice"],
            json!({"type": "function", "function": {"name": "read"}})
        );
        let mut no_tools = json!({});
        apply_openai_chat_options(
            &mut no_tools,
            &config,
            false,
            Some(chat_session(
                "session_123",
                None,
                None,
                Some(&json!({"toolChoice": "none"})),
                None,
            )),
        )
        .unwrap();
        assert!(no_tools.get("tool_choice").is_none());
        assert!(
            apply_openai_chat_options(
                &mut no_tools,
                &config,
                true,
                Some(chat_session(
                    "session_123",
                    None,
                    None,
                    Some(&json!({"toolChoice": {"type": "sometimes"}})),
                    None,
                )),
            )
            .is_err()
        );

        let compatible = ProviderConfig {
            mode: "custom".to_string(),
            base_url: "https://api.compatible.test/v1".to_string(),
            ..config.clone()
        };
        let mut body = json!({});
        apply_openai_chat_options(
            &mut body,
            &compatible,
            false,
            Some(chat_session(
                "session_123",
                None,
                None,
                Some(&json!({"store": true, "reasoningEffort": "max"})),
                None,
            )),
        )
        .unwrap();
        assert!(body.get("store").is_none());
        assert!(body.get("prompt_cache_key").is_none());
        assert_eq!(body["reasoning_effort"], json!("max"));

        let host = ProviderConfig {
            mode: "custom".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            ..config
        };
        let mut body = json!({});
        apply_openai_chat_options(&mut body, &host, false, None).unwrap();
        assert_eq!(body["store"], json!(false));
        assert!(body.get("prompt_cache_key").is_none());
    }

    #[test]
    fn openai_chat_cache_ttl_key_and_custom_effort_rules() {
        let config = ProviderConfig {
            mode: "openai".to_string(),
            base_url: "https://api.example.test/v1".to_string(),
            api_key: "test".to_string(),
            model: "gpt-5-nano".to_string(),
        };
        let native = json!({"reasoningEffort": "experimental", "textVerbosity": "verbose"});
        let mut body = json!({});
        apply_openai_chat_options(
            &mut body,
            &config,
            false,
            Some(chat_session(
                "session_123",
                Some("high"),
                Some("low"),
                Some(&native),
                Some("1h"),
            )),
        )
        .unwrap();
        assert_eq!(body["reasoning_effort"], json!("experimental"));
        assert_eq!(body["verbosity"], json!("verbose"));
        assert_eq!(body["store"], json!(false));
        assert_eq!(body["prompt_cache_key"], json!("session_123"));
        assert_eq!(body["prompt_cache_options"], json!({"ttl": "1h"}));
        assert!(body.get("prompt_cache_retention").is_none());

        let mut body = json!({});
        apply_openai_chat_options(
            &mut body,
            &config,
            false,
            Some(chat_session("session_123", None, None, None, Some("24h"))),
        )
        .unwrap();
        assert_eq!(body["prompt_cache_retention"], json!("24h"));
        assert!(body.get("prompt_cache_options").is_none());

        let error = apply_openai_chat_options(
            &mut json!({}),
            &config,
            false,
            Some(chat_session(
                "session_123",
                None,
                None,
                None,
                Some("future-ttl"),
            )),
        )
        .unwrap_err();
        assert!(error.to_string().contains("cache.ttl"), "{error}");

        let openrouter = ProviderConfig {
            mode: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            model: "anthropic/claude-sonnet-4-5".to_string(),
            ..config.clone()
        };
        let mut body = json!({});
        apply_openai_chat_options(
            &mut body,
            &openrouter,
            false,
            Some(chat_session(
                "session_123",
                Some("high"),
                None,
                None,
                Some("1h"),
            )),
        )
        .unwrap();
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
        assert!(body.get("reasoning_effort").is_none());
        assert_eq!(body["prompt_cache_key"], json!("session_123"));
        assert!(body.get("prompt_cache_options").is_none());
        assert!(body.get("store").is_none());

        let long = "é".repeat(70);
        let mut body = json!({});
        apply_openai_chat_options(
            &mut body,
            &config,
            false,
            Some(chat_session(&long, None, None, None, None)),
        )
        .unwrap();
        assert_eq!(
            body["prompt_cache_key"].as_str().unwrap().chars().count(),
            64
        );
    }

    #[test]
    fn openai_chat_parallel_tool_calls_requires_tools_and_drops_malformed_options() {
        let config = ProviderConfig {
            mode: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            api_key: "test".to_string(),
            model: "gpt-5-nano".to_string(),
        };
        let native = json!({
            "parallelToolCalls": false,
            "metadata": {"tenant": 7},
            "safetyIdentifier": "",
            "serviceTier": "",
            "textVerbosity": ""
        });
        let mut body = json!({});
        apply_openai_chat_options(
            &mut body,
            &config,
            false,
            Some(chat_session(
                "session_123",
                Some("high"),
                None,
                Some(&native),
                None,
            )),
        )
        .unwrap();
        assert!(body.get("parallel_tool_calls").is_none());
        assert!(body.get("metadata").is_none());
        assert!(body.get("safety_identifier").is_none());
        assert!(body.get("service_tier").is_none());
        assert!(body.get("verbosity").is_none());

        let mut body = json!({});
        apply_openai_chat_options(
            &mut body,
            &config,
            true,
            Some(chat_session("session_123", None, None, Some(&native), None)),
        )
        .unwrap();
        assert_eq!(body["parallel_tool_calls"], json!(false));
    }

    fn chat_marker_body(
        config: &ProviderConfig,
        messages: &[ChatMessage],
        tools: &[Value],
        cache_ttl: Option<&str>,
    ) -> (Value, Vec<Value>) {
        let mut serialized = serde_json::to_value(messages).unwrap();
        normalize_function_arguments(&mut serialized);
        let mut serialized_tools = tools.to_vec();
        let session = chat_session("session_123", None, None, None, cache_ttl);
        apply_openai_chat_cache_markers(
            &mut serialized,
            &mut serialized_tools,
            messages,
            config,
            Some(session),
        );
        (serialized, serialized_tools)
    }

    #[test]
    fn openai_chat_digitalocean_and_openrouter_cache_markers() {
        let digitalocean = ProviderConfig {
            mode: "digitalocean".to_string(),
            base_url: "https://inference.do-ai.run/v1".to_string(),
            api_key: "test".to_string(),
            model: "anthropic-claude-fable-5.1".to_string(),
        };
        let (messages, tools) = chat_marker_body(
            &digitalocean,
            &[
                ChatMessage::system("Base agent"),
                ChatMessage::user("Hello"),
            ],
            &[read_tool()],
            None,
        );
        assert_eq!(
            messages,
            json!([
                {
                    "role": "system",
                    "content": [{
                        "type": "text",
                        "text": "Base agent",
                        "cache_control": {"type": "ephemeral"},
                    }],
                },
                {
                    "role": "user",
                    "content": [{
                        "type": "text",
                        "text": "Hello",
                        "cache_control": {"type": "ephemeral"},
                    }],
                },
            ])
        );
        assert_eq!(tools[0]["cache_control"], json!({"type": "ephemeral"}));

        let openrouter = ProviderConfig {
            mode: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            api_key: "test".to_string(),
            model: "~anthropic/claude-sonnet-latest".to_string(),
        };
        let (messages, tools) = chat_marker_body(
            &openrouter,
            &[
                ChatMessage::system("Base agent"),
                ChatMessage::user("Hello"),
            ],
            &[read_tool()],
            Some("1h"),
        );
        assert_eq!(
            messages[0]["content"],
            json!([{
                "type": "text",
                "text": "Base agent",
                "cache_control": {"type": "ephemeral", "ttl": "1h"},
            }])
        );
        assert_eq!(
            messages[1]["content"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
        assert_eq!(
            tools[0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
    }

    #[test]
    fn openai_chat_qwen_cache_markers_skip_tools_and_mark_tool_results() {
        let qwen = ProviderConfig {
            mode: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            api_key: "test".to_string(),
            model: "qwen/qwen3-coder-plus".to_string(),
        };
        let (messages, tools) = chat_marker_body(
            &qwen,
            &[
                ChatMessage::system("Base agent"),
                ChatMessage::user("Call the tool"),
                ChatMessage::assistant_tool_calls(
                    None,
                    vec![ToolCall::function("call_1", "lookup", "{}")],
                ),
                ChatMessage::tool("call_1", "Done"),
            ],
            &[read_tool()],
            None,
        );
        assert!(tools[0].get("cache_control").is_none());
        assert_eq!(
            messages[0]["content"],
            json!([{
                "type": "text",
                "text": "Base agent",
                "cache_control": {"type": "ephemeral"},
            }])
        );
        assert_eq!(messages[1]["content"], json!("Call the tool"));
        assert_eq!(
            messages[3]["content"],
            json!([{
                "type": "text",
                "text": "Done",
                "cache_control": {"type": "ephemeral"},
            }])
        );

        let (messages, tools) = chat_marker_body(
            &qwen,
            &[
                ChatMessage::system("Base agent"),
                ChatMessage::user("Hello"),
            ],
            &[read_tool()],
            None,
        );
        assert!(tools[0].get("cache_control").is_none());
        assert_eq!(
            messages[1]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn openai_chat_implicit_route_emits_no_markers() {
        let config = ProviderConfig {
            mode: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            api_key: "test".to_string(),
            model: "openai/gpt-5-mini".to_string(),
        };
        let (messages, tools) = chat_marker_body(
            &config,
            &[
                ChatMessage::system("Base agent"),
                ChatMessage::user("Hello"),
            ],
            &[read_tool()],
            Some("1h"),
        );
        assert_eq!(
            messages,
            json!([
                {"role": "system", "content": "Base agent"},
                {"role": "user", "content": "Hello"},
            ])
        );
        assert!(tools[0].get("cache_control").is_none());

        let mut body = json!({"messages": messages, "tools": tools});
        let session = chat_session("session_123", None, None, None, Some("1h"));
        apply_openai_chat_options(&mut body, &config, true, Some(session)).unwrap();
        assert_eq!(body["prompt_cache_options"], json!({"ttl": "1h"}));
        assert_eq!(body["prompt_cache_key"], json!("session_123"));
    }

    #[test]
    fn openai_chat_marks_wrapped_system_updates_and_assistant_text() {
        let config = ProviderConfig {
            mode: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            api_key: "test".to_string(),
            model: "anthropic/claude-sonnet-4.6".to_string(),
        };
        let (messages, tools) = chat_marker_body(
            &config,
            &[
                ChatMessage::system("Base agent"),
                ChatMessage::user("Start"),
                ChatMessage::system("Updated instructions"),
            ],
            &[read_tool()],
            None,
        );
        assert_eq!(tools[0]["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(
            messages[0]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(messages.as_array().unwrap().len(), 2);
        assert_eq!(
            messages[1]["content"],
            json!([
                {"type": "text", "text": "Start"},
                {
                    "type": "text",
                    "text": "<system-update>\nUpdated instructions\n</system-update>",
                    "cache_control": {"type": "ephemeral"},
                },
            ])
        );

        let (messages, _) = chat_marker_body(
            &config,
            &[ChatMessage::user("Hi"), ChatMessage::assistant("Reply")],
            &[],
            None,
        );
        assert_eq!(messages[0]["content"], json!("Hi"));
        assert_eq!(
            messages[1]["content"],
            json!([{
                "type": "text",
                "text": "Reply",
                "cache_control": {"type": "ephemeral"},
            }])
        );
    }

    #[test]
    fn openai_chat_lowers_media_kinds_files_audio_and_video() {
        let messages = vec![ChatMessage::user_with_images(
            "files",
            vec![
                ImagePart {
                    url: "data:application/pdf;base64,JVBERi0xLjQ=".to_string(),
                    note: "report.pdf".to_string(),
                    mime_type: None,
                    native: None,
                },
                ImagePart {
                    url: "data:audio/x-wav;base64,UklGRg==".to_string(),
                    note: String::new(),
                    mime_type: None,
                    native: None,
                },
                ImagePart {
                    url: "data:image/png;base64,SUQz".to_string(),
                    note: String::new(),
                    mime_type: Some("audio/mpeg".to_string()),
                    native: None,
                },
                ImagePart {
                    url: "SUQz".to_string(),
                    note: String::new(),
                    mime_type: Some("audio/mp3".to_string()),
                    native: None,
                },
                ImagePart {
                    url: "https://example.test/x.png".to_string(),
                    note: String::new(),
                    mime_type: Some("image/png".to_string()),
                    native: None,
                },
                ImagePart {
                    url: "https://example.test/clip.mp4".to_string(),
                    note: String::new(),
                    mime_type: Some("video/mp4".to_string()),
                    native: None,
                },
            ],
        )];
        let value = lower_openai_chat_messages(&messages).unwrap();
        assert_eq!(
            value[0]["content"],
            json!([
                {"type": "text", "text": "files\n- report.pdf"},
                {
                    "type": "file",
                    "file": {
                        "filename": "report.pdf",
                        "file_data": "data:application/pdf;base64,JVBERi0xLjQ=",
                    },
                },
                {
                    "type": "input_audio",
                    "input_audio": {"data": "UklGRg==", "format": "wav"},
                },
                {
                    "type": "input_audio",
                    "input_audio": {"data": "SUQz", "format": "mp3"},
                },
                {
                    "type": "input_audio",
                    "input_audio": {"data": "SUQz", "format": "mp3"},
                },
                {"type": "image_url", "image_url": {"url": "https://example.test/x.png"}},
                {"type": "video_url", "video_url": {"url": "https://example.test/clip.mp4"}},
            ])
        );

        let remote_audio = lower_openai_chat_messages(&[ChatMessage::user_with_images(
            "",
            vec![ImagePart {
                url: "https://example.test/interview.wav".to_string(),
                note: String::new(),
                mime_type: Some("audio/wav".to_string()),
                native: None,
            }],
        )])
        .unwrap_err();
        assert!(
            remote_audio.to_string().contains("requires inline media"),
            "{remote_audio}"
        );
        let unsupported = lower_openai_chat_messages(&[ChatMessage::user_with_images(
            "",
            vec![ImagePart {
                url: "data:text/plain;base64,aGk=".to_string(),
                note: String::new(),
                mime_type: None,
                native: None,
            }],
        )])
        .unwrap_err();
        assert!(
            unsupported
                .to_string()
                .contains("does not support media type text/plain"),
            "{unsupported}"
        );
    }
    #[test]
    fn parses_cache_write_zero_provider_cost_and_authoritative_zero() {
        let usage = parse_usage(&json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "total_tokens": 120,
            "prompt_tokens_details": {
                "cached_tokens": 80,
                "cache_write_tokens": 10
            },
            "completion_tokens_details": {"reasoning_tokens": 5},
            "cost": 0
        }));
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.cached_tokens, 80);
        assert_eq!(usage.cache_write_tokens, 10);
        assert_eq!(usage.output_tokens, 20);
        assert_eq!(usage.reasoning_tokens, 5);
        assert_eq!(usage.cost, 0.0);
        assert!(usage.cost_from_provider);
        let pricing = ModelPricing {
            input: 1.0,
            cached_input: 0.1,
            cache_write_input: 0.5,
            output: 2.0,
        };
        // fresh 10*1 + cache read 80*0.1 + write 10*0.5 + output 20*2 = 63 millionths
        assert!((pricing.cost(&usage) - 0.000063).abs() < 1e-9);

        let fallbacks = parse_usage(&json!({
            "prompt_tokens": 10,
            "completion_tokens": 2,
            "total_tokens": 12,
            "prompt_cache_hit_tokens": 4,
            "cache_created_input_tokens": 1,
            "reasoning_tokens": 1
        }));
        assert_eq!(fallbacks.cached_tokens, 4);
        assert_eq!(fallbacks.cache_write_tokens, 1);
        assert_eq!(fallbacks.reasoning_tokens, 1);
        assert!(!fallbacks.cost_from_provider);
        assert_eq!(fallbacks.cost, 0.0);

        let copilot = parse_usage(&json!({
            "prompt_tokens": 3,
            "completion_tokens": 2,
            "reasoning_tokens": 1,
            "total_tokens": 6
        }));
        assert_eq!(copilot.output_tokens, 3);
    }
}
