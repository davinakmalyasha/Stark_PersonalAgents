//! Generate service + tools — ports of upstream
//! `packages/core/src/generate.ts` resolution/error taxonomy,
//! `tool/plugin/image-generate.ts`, and `tool/plugin/classify.ts`.
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/generate.ts,
//! tool/plugin/image-generate.ts):
//! - The image tool runs in the foreground (upstream backgrounds it
//!   as a Job with a synthetic completion notice); the notice text
//!   format is kept but delivery is the synchronous tool result.
//! - Video generation is not implemented (no Stark video provider
//!   kind exists): the REST video routes resolve models and fail
//!   with the typed not-found/provider errors, and no video tool is
//!   registered until a video-capable provider kind lands.
//! - Speech generation runs over the OpenAI-compatible
//!   `/audio/speech` endpoint only: providers without a `base_url`
//!   (native SDK providers) fail with the typed unavailable error,
//!   and `timestamps: true` is rejected (no timestamp channel).
//! - Permission assertions (`generate_image`, `edit` on the target)
//!   map to Stark's sandbox/approval checks: writes outside the
//!   workspace need broker approval, `approval: never` refuses.
//! - Decisions run over chat completions with JSON prompting
//!   (upstream uses provider-native structured outputs per model
//!   package); probabilities are validated/renormalized here.
//! - `classify` falls back to the session chat model when no
//!   decision-typed model is configured.

use std::path::{Path, PathBuf};

use base64::Engine as _;
use serde_json::{Value, json};
use stark_config::{ConfigStore, ModelSpec};
use stark_providers::{
    ChatMessage, Provider, ProviderConfig, ProviderError, ProviderProtocol, ProviderSession,
};
use stark_tools::{ToolContext, ToolOutcome};

// ---------------------------------------------------------------------------
// Errors (upstream Generate.Error taxonomy)

#[derive(Debug, Clone)]
pub enum GenerateError {
    ModelNotFound {
        provider_id: String,
        model_id: String,
        message: String,
    },
    Unsupported {
        provider_id: String,
        model_id: String,
        capability: String,
        message: String,
    },
    Invalid {
        message: String,
        field: Option<String>,
    },
    Provider {
        provider_id: String,
        /// Upstream `Generate.ProviderFailure` reason.
        reason: String,
        message: String,
        status: Option<u16>,
        retry_after_ms: Option<i64>,
    },
    Unavailable {
        message: String,
        service: Option<String>,
    },
}

impl GenerateError {
    pub fn message(&self) -> String {
        match self {
            Self::ModelNotFound { message, .. }
            | Self::Unsupported { message, .. }
            | Self::Invalid { message, .. }
            | Self::Provider { message, .. }
            | Self::Unavailable { message, .. } => message.clone(),
        }
    }
    pub fn http_status(&self) -> u16 {
        match self {
            Self::ModelNotFound { .. } => 404,
            Self::Unsupported { .. } => 422,
            Self::Invalid { .. } => 400,
            Self::Provider { .. } => 502,
            Self::Unavailable { .. } => 503,
        }
    }
    /// Upstream `providerFailure` reason taxonomy, mapped from the
    /// provider error class / status.
    fn provider_failure_reason(error: &ProviderError) -> &'static str {
        match error {
            ProviderError::MissingApiKey => "authentication",
            ProviderError::UsageLimit(_) => "rate_limit",
            ProviderError::ContentFilter(_) => "content_filter",
            ProviderError::HttpStatus { status, .. } => match *status {
                401 | 403 => "authentication",
                429 => "rate_limit",
                400 | 413 | 422 => "invalid_request",
                503 | 529 => "overloaded",
                _ => "provider",
            },
            ProviderError::Request(_)
            | ProviderError::Transport(_)
            | ProviderError::Stream { .. }
            | ProviderError::InvalidOutput { .. }
            | ProviderError::Json(_) => "provider",
        }
    }
    fn provider(provider_id: &str, error: ProviderError) -> Self {
        let reason = Self::provider_failure_reason(&error).to_string();
        match error {
            ProviderError::HttpStatus { status, body, .. } => Self::Provider {
                provider_id: provider_id.to_string(),
                reason,
                message: body,
                status: Some(status),
                retry_after_ms: None,
            },
            ProviderError::MissingApiKey => Self::Provider {
                provider_id: provider_id.to_string(),
                reason,
                message: "missing API key for provider".to_string(),
                status: None,
                retry_after_ms: None,
            },
            other => Self::Provider {
                provider_id: provider_id.to_string(),
                reason,
                message: other.to_string(),
                status: None,
                retry_after_ms: None,
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Model resolution

#[derive(Clone, Debug)]
pub struct ResolvedModel {
    pub provider_id: String,
    pub model_key: String,
    pub canonical_id: String,
    pub variant: Option<String>,
}

fn parse_ref(reference: &str) -> (Option<String>, String, Option<String>) {
    let (main, variant) = match reference.split_once('#') {
        Some((main, variant)) if !variant.is_empty() => (main, Some(variant.to_string())),
        _ => (reference, None),
    };
    match main.split_once('/') {
        Some((provider, model)) => (Some(provider.to_string()), model.to_string(), variant),
        None => (None, main.to_string(), variant),
    }
}

fn resolved_native_options(harness_root: &Path, resolved: &ResolvedModel) -> Option<Value> {
    crate::plugins::resolve_native_options_for(
        harness_root,
        &resolved.provider_id,
        &resolved.canonical_id,
        resolved.variant.as_deref(),
    )
}

fn resolved_cache_ttl(harness_root: &Path, resolved: &ResolvedModel) -> Option<String> {
    crate::plugins::resolve_cache_ttl(
        harness_root,
        &resolved.provider_id,
        &resolved.canonical_id,
        resolved.variant.as_deref(),
    )
}

fn find_model<'a>(
    providers: &'a stark_config::ProvidersFile,
    provider_id: &str,
    requested: &str,
) -> Option<(&'a str, &'a ModelSpec)> {
    let spec = providers.providers.get(provider_id)?;
    spec.models
        .iter()
        .find(|(key, model)| key.as_str() == requested || model.matches(requested))
        .map(|(key, model)| (key.as_str(), model))
}

fn check_kind(
    provider_id: &str,
    model_key: &str,
    model: &ModelSpec,
    kind: &str,
    variant: Option<&str>,
) -> Result<ResolvedModel, GenerateError> {
    if model.model_kind() != kind {
        return Err(GenerateError::Unsupported {
            provider_id: provider_id.to_string(),
            model_id: model.id.clone(),
            capability: kind.to_string(),
            message: format!(
                "Model {provider_id}/{} is a {} model, not a {kind} model",
                model.id,
                model.model_kind()
            ),
        });
    }
    Ok(ResolvedModel {
        provider_id: provider_id.to_string(),
        model_key: model_key.to_string(),
        canonical_id: model.id.clone(),
        variant: variant.map(str::to_string),
    })
}

fn resolve_explicit(
    providers: &stark_config::ProvidersFile,
    reference: &str,
    kind: &str,
) -> Result<ResolvedModel, GenerateError> {
    let (provider_part, model_part, variant) = parse_ref(reference);
    let search = |provider_id: &str| find_model(providers, provider_id, &model_part);
    if let Some(provider_id) = &provider_part {
        return match search(provider_id) {
            Some((key, model)) => check_kind(provider_id, key, model, kind, variant.as_deref()),
            None => Err(GenerateError::ModelNotFound {
                provider_id: provider_id.clone(),
                model_id: model_part.clone(),
                message: format!("Model {provider_id}/{model_part} was not found"),
            }),
        };
    }
    for provider_id in providers.providers.keys() {
        if let Some((key, model)) = search(provider_id) {
            return check_kind(provider_id, key, model, kind, variant.as_deref());
        }
    }
    Err(GenerateError::ModelNotFound {
        provider_id: String::new(),
        model_id: model_part.clone(),
        message: format!("No model matches '{reference}'"),
    })
}

fn first_of_kind(
    providers: &stark_config::ProvidersFile,
    provider_id: &str,
    kind: &str,
) -> Option<ResolvedModel> {
    let spec = providers.providers.get(provider_id)?;
    spec.models
        .iter()
        .find(|(_, model)| model.model_kind() == kind)
        .map(|(key, model)| ResolvedModel {
            provider_id: provider_id.to_string(),
            model_key: key.clone(),
            canonical_id: model.id.clone(),
            variant: None,
        })
}

/// Resolves a generate model: explicit ref → configured experimental
/// default → session provider's first of kind → active provider →
/// any provider (upstream `resolveModel` order).
pub fn resolve_generate_model(
    harness_root: &Path,
    workspace: Option<&Path>,
    kind: &str,
    explicit: Option<&str>,
    session_model: Option<&str>,
) -> Result<ResolvedModel, GenerateError> {
    let config = ConfigStore::open(harness_root);
    let providers = config.providers();
    if let Some(reference) = explicit.filter(|s| !s.trim().is_empty()) {
        return resolve_explicit(&providers, reference, kind);
    }
    let entries = stark_config::document::load_documents(harness_root, workspace);
    let config_key = match kind {
        "image" => "image_generate",
        "video" => "video_generate",
        _ => "",
    };
    if !config_key.is_empty()
        && let Some(configured) = stark_config::document::experimental_model(&entries, config_key)
        && let Ok(resolved) = resolve_explicit(&providers, &configured, kind)
    {
        return Ok(resolved);
    }
    if let Some(session_model) = session_model
        && let Some((provider_id, _)) = session_model.split_once('/')
        && let Some(resolved) = first_of_kind(&providers, provider_id, kind)
    {
        return Ok(resolved);
    }
    let active = providers.active_id();
    if let Some(resolved) = first_of_kind(&providers, &active, kind) {
        return Ok(resolved);
    }
    for provider_id in providers.providers.keys() {
        if let Some(resolved) = first_of_kind(&providers, provider_id, kind) {
            return Ok(resolved);
        }
    }
    Err(GenerateError::ModelNotFound {
        provider_id: String::new(),
        model_id: String::new(),
        message: format!("No {kind} model is available"),
    })
}

/// Whether the catalog declares any model of `kind`.
pub fn catalog_has_kind(harness_root: &Path, kind: &str) -> bool {
    let config = ConfigStore::open(harness_root);
    let providers = config.providers();
    providers
        .providers
        .values()
        .any(|spec| spec.models.values().any(|model| model.model_kind() == kind))
}

pub fn build_provider(
    harness_root: &Path,
    resolved: &ResolvedModel,
) -> Result<Provider, GenerateError> {
    let config = ConfigStore::open(harness_root);
    let providers = config.providers();
    let Some(spec) = providers.providers.get(&resolved.provider_id) else {
        return Err(GenerateError::ModelNotFound {
            provider_id: resolved.provider_id.clone(),
            model_id: resolved.canonical_id.clone(),
            message: format!("provider '{}' was not found", resolved.provider_id),
        });
    };
    let provider_config = ProviderConfig {
        mode: resolved.provider_id.clone(),
        base_url: spec.base_url.clone(),
        api_key: config.resolve_key(&resolved.provider_id),
        model: resolved.canonical_id.clone(),
    };
    let protocol = ProviderProtocol::from_kind(&spec.kind).unwrap_or(ProviderProtocol::OpenAiChat);
    Provider::new(provider_config)
        .map(|provider| provider.with_protocol(protocol))
        .map_err(|error| GenerateError::Unavailable {
            message: error.to_string(),
            service: Some("provider".to_string()),
        })
}

// ---------------------------------------------------------------------------
// Image

/// Upstream `Generate.ImageAspect`: `^\d+(?:\.\d+)?:\d+(?:\.\d+)?$`.
pub fn valid_image_aspect(aspect: &str) -> bool {
    let Some((width, height)) = aspect.split_once(':') else {
        return false;
    };
    let number = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|character| character.is_ascii_digit() || character == '.')
            && part.matches('.').count() <= 1
            && !part.starts_with('.')
            && !part.ends_with('.')
    };
    number(width) && number(height)
}

fn aspect_size(aspect: Option<&str>, resolution: Option<&str>) -> Option<String> {
    let (a, b) = aspect.and_then(|text| {
        let (a, b) = text.split_once(':')?;
        Some((a.trim().parse::<f64>().ok()?, b.trim().parse::<f64>().ok()?))
    })?;
    if a <= 0.0 || b <= 0.0 {
        return None;
    }
    let base = match resolution.unwrap_or("1K") {
        "2K" => 2048.0,
        "4K" => 4096.0,
        other => other
            .trim_end_matches(['K', 'k'])
            .parse::<f64>()
            .map(|n| (n * 1024.0).max(64.0))
            .unwrap_or(1024.0),
    };
    let scale = base / a.max(b);
    let round8 = |v: f64| ((v / 8.0).round() * 8.0).max(8.0) as u32;
    Some(format!("{}x{}", round8(a * scale), round8(b * scale)))
}

/// Stateless image generation/edit (upstream `Generate.image`).
#[allow(clippy::too_many_arguments)]
pub async fn image(
    harness_root: &Path,
    workspace: Option<&Path>,
    explicit_model: Option<&str>,
    session_model: Option<&str>,
    prompt: &str,
    images: &[(Vec<u8>, String, String)],
    n: u32,
    aspect: Option<&str>,
    resolution: Option<&str>,
) -> Result<Value, GenerateError> {
    let resolved = resolve_generate_model(
        harness_root,
        workspace,
        "image",
        explicit_model,
        session_model,
    )?;
    let provider = build_provider(harness_root, &resolved)?;
    let size = aspect_size(aspect, resolution);
    let generated = provider
        .generate_image_for(&resolved.canonical_id, prompt, images, n, size.as_deref())
        .await
        .map_err(|error| GenerateError::provider(&resolved.provider_id, error))?;
    let images_json: Vec<Value> = generated
        .iter()
        .map(|(bytes, mime)| {
            json!({
                "type": "image",
                "data": base64::engine::general_purpose::STANDARD.encode(bytes),
                "mime": mime,
            })
        })
        .collect();
    Ok(json!({"images": images_json}))
}

// ---------------------------------------------------------------------------
// Transcription

#[allow(clippy::too_many_arguments)]
fn transcription_supports_timestamps(model_id: &str, timestamps: &str) -> bool {
    let model = model_id.to_ascii_lowercase();
    // Upstream OpenAI-transcription protocol `capabilities(model)`:
    // whisper* and jeff-asr return segment + word times; diarize models
    // return segments only.
    if model.starts_with("whisper") || model == "jeff-asr" {
        matches!(timestamps, "segment" | "word")
    } else if model.contains("diarize") {
        timestamps == "segment"
    } else {
        false
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn transcription(
    harness_root: &Path,
    workspace: Option<&Path>,
    explicit_model: Option<&str>,
    session_model: Option<&str>,
    audio: &[u8],
    filename: &str,
    mime: &str,
    language: Option<&str>,
    prompt: Option<&str>,
    timestamps: Option<&str>,
) -> Result<Value, GenerateError> {
    if let Some(timestamps) = timestamps
        && !matches!(timestamps, "segment" | "word")
    {
        return Err(GenerateError::Invalid {
            message: "timestamps must be \"segment\" or \"word\"".to_string(),
            field: Some("timestamps".to_string()),
        });
    }
    let resolved = resolve_generate_model(
        harness_root,
        workspace,
        "transcription",
        explicit_model,
        session_model,
    )?;
    if let Some(timestamps) = timestamps
        && !transcription_supports_timestamps(&resolved.canonical_id, timestamps)
    {
        return Err(GenerateError::Unsupported {
            provider_id: resolved.provider_id.clone(),
            model_id: resolved.canonical_id.clone(),
            capability: "media.timestamps".to_string(),
            message: format!(
                "{} does not return {timestamps} timestamps",
                resolved.canonical_id
            ),
        });
    }
    let provider = build_provider(harness_root, &resolved)?;
    let result = provider
        .transcribe_for(
            &resolved.canonical_id,
            audio,
            filename,
            mime,
            language,
            prompt,
            timestamps,
        )
        .await
        .map_err(|error| GenerateError::provider(&resolved.provider_id, error))?;
    let mut out = json!({"text": result.text});
    if let Some(language) = result.language {
        out["language"] = json!(language);
    }
    if let Some(duration) = result.duration {
        out["duration"] = json!(duration);
    }
    // Times come back only when asked for, so a plain request answers the same.
    if timestamps.is_some() {
        if let Some(segments) = result.segments {
            out["segments"] = json!(segments.iter().map(|item| item.json()).collect::<Vec<_>>());
        }
        if let Some(words) = result.words {
            out["words"] = json!(words.iter().map(|item| item.json()).collect::<Vec<_>>());
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Speech

/// Media type for a speech format (upstream core `speechTypes`;
/// unset defaults to mp3, unknown formats are octet-stream).
pub fn speech_media_type(format: Option<&str>) -> &'static str {
    // Upstream `speechTypes[format ?? "mp3"] ?? "application/octet-stream"`
    // (exact key lookup: unknown or differently cased formats fall back).
    match format {
        Some("wav") => "audio/wav",
        Some("pcm") => "audio/pcm",
        Some("opus") => "audio/ogg",
        Some("aac") => "audio/aac",
        Some("flac") => "audio/flac",
        Some("mp3") | None => "audio/mpeg",
        Some(_) => "application/octet-stream",
    }
}

/// OpenAI-compatible `/audio/speech` request body (upstream
/// openai-speech protocol mapping): `native` keys merge last.
#[allow(clippy::too_many_arguments)]
pub fn speech_request_body(
    model: &str,
    text: &str,
    voice: Option<&str>,
    format: Option<&str>,
    speed: Option<f64>,
    language: Option<&str>,
    instructions: Option<&str>,
    native: Option<&Value>,
) -> Value {
    let mut body = json!({"model": model, "input": text});
    if let Some(voice) = voice.filter(|value| !value.is_empty()) {
        body["voice"] = json!(voice);
    }
    if let Some(instructions) = instructions.filter(|value| !value.is_empty()) {
        body["instructions"] = json!(instructions);
    }
    if let Some(format) = format.filter(|value| !value.is_empty()) {
        body["response_format"] = json!(format);
    }
    if let Some(speed) = speed {
        body["speed"] = json!(speed);
    }
    if let Some(language) = language.filter(|value| !value.is_empty()) {
        body["language"] = json!(language);
    }
    if let Some(native) = native.and_then(Value::as_object) {
        for (key, value) in native {
            body[key.clone()] = value.clone();
        }
    }
    body
}

/// Stateless speech generation (upstream `Generate.speech`): returns
/// the audio bytes and the format's media type.
#[allow(clippy::too_many_arguments)]
pub async fn speech(
    harness_root: &Path,
    workspace: Option<&Path>,
    explicit_model: Option<&str>,
    session_model: Option<&str>,
    text: &str,
    voice: Option<&str>,
    format: Option<&str>,
    speed: Option<f64>,
    language: Option<&str>,
    instructions: Option<&str>,
    timestamps: bool,
    native: Option<&Value>,
) -> Result<(Vec<u8>, String), GenerateError> {
    if text.is_empty() {
        return Err(GenerateError::Invalid {
            message: "text is required".to_string(),
            field: Some("text".to_string()),
        });
    }
    if let Some(speed) = speed
        && (!speed.is_finite() || speed <= 0.0)
    {
        return Err(GenerateError::Invalid {
            message: "speed must be greater than 0".to_string(),
            field: Some("speed".to_string()),
        });
    }
    if timestamps {
        return Err(GenerateError::Invalid {
            message: "the OpenAI-compatible speech endpoint does not return timestamps".to_string(),
            field: Some("timestamps".to_string()),
        });
    }
    let resolved = resolve_generate_model(
        harness_root,
        workspace,
        "speech",
        explicit_model,
        session_model,
    )?;
    let provider = build_provider(harness_root, &resolved)?;
    if provider.config().base_url.trim().is_empty() {
        return Err(GenerateError::Unavailable {
            message: format!(
                "provider '{}' has no base_url; speech generation needs an OpenAI-compatible endpoint",
                resolved.provider_id
            ),
            service: Some("provider".to_string()),
        });
    }
    let body = speech_request_body(
        &resolved.canonical_id,
        text,
        voice,
        format,
        speed,
        language,
        instructions,
        native,
    );
    let bytes = provider
        .speech_for(&body)
        .await
        .map_err(|error| GenerateError::provider(&resolved.provider_id, error))?;
    Ok((bytes, speech_media_type(format).to_string()))
}

// ---------------------------------------------------------------------------
// Decisions (over chat completions)

fn part_text(part: &Value) -> String {
    match part.get("type").and_then(Value::as_str) {
        Some("json") => part
            .get("value")
            .map(|value| value.to_string())
            .unwrap_or_default(),
        Some("file") => format!(
            "[file part omitted: {}]",
            part.get("mime")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream")
        ),
        _ => part
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    }
}

fn clamp_probability(value: f64) -> Option<f64> {
    value.is_finite().then(|| value.clamp(0.0, 1.0))
}

fn renormalize(values: &mut [f64]) {
    let sum: f64 = values.iter().sum();
    if sum > 0.0 {
        for value in values.iter_mut() {
            *value /= sum;
        }
    } else if !values.is_empty() {
        let uniform = 1.0 / values.len() as f64;
        values.fill(uniform);
    }
}

fn choice_key(value: &Value) -> String {
    match value {
        Value::Bool(flag) => flag.to_string(),
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        other => other.to_string(),
    }
}

/// Stateless decisions over a chat model (upstream
/// `Generate.decisions`): one JSON-mode call, probabilities
/// validated and renormalized per question.
pub async fn decisions(
    harness_root: &Path,
    workspace: Option<&Path>,
    explicit_model: Option<&str>,
    session_model: Option<&str>,
    input_parts: &[Value],
    questions: &[Value],
) -> Result<Value, GenerateError> {
    let resolved = resolve_generate_model(
        harness_root,
        workspace,
        "decision",
        explicit_model,
        session_model,
    )
    .or_else(|decision_error| {
        // No decision-typed model: fall back to the session chat model.
        match resolve_generate_model(
            harness_root,
            workspace,
            "chat",
            explicit_model,
            session_model,
        ) {
            Ok(chat) => Ok(chat),
            Err(_) => Err(decision_error),
        }
    })?;
    let provider = build_provider(harness_root, &resolved)?;
    let evidence = input_parts
        .iter()
        .map(part_text)
        .collect::<Vec<_>>()
        .join("\n");
    let schema_description: Vec<Value> = questions
        .iter()
        .map(|question| {
            let name = question.get("name").and_then(Value::as_str).unwrap_or("");
            let kind = question.get("type").and_then(Value::as_str).unwrap_or("");
            match kind {
                "predicate" => json!({
                    "name": name, "type": "predicate",
                    "answer": {"name": name, "type": "predicate", "probability": "0..1"},
                    "instructions": question.get("instructions"),
                    "criteria": question.get("criteria"),
                }),
                "choice" => json!({
                    "name": name, "type": "choice",
                    "answer": {"name": name, "type": "choice", "choice": "one of the values", "probabilities": [{"value": "each value", "probability": "0..1"}], "confidence": "0..1"},
                    "instructions": question.get("instructions"),
                    "choices": question.get("choices"),
                }),
                "score" => json!({
                    "name": name, "type": "score",
                    "answer": {"name": name, "type": "score", "score": "probability-weighted level index", "probabilities": [{"value": 0, "label": "each level", "probability": "0..1"}], "confidence": "0..1"},
                    "instructions": question.get("instructions"),
                    "levels": question.get("levels"),
                }),
                _ => json!({"name": name, "type": kind, "instructions": question.get("instructions")}),
            }
        })
        .collect();
    let system = "You are a classifier. Answer each question about the input with probabilities, not prose. Reply with exactly one JSON object {\"answers\":[...]} with one answer per question in order, matching these shapes:\n"
        .to_string()
        + &serde_json::to_string(&schema_description).unwrap_or_default();
    let user = format!("Input:\n{evidence}");
    let affinity = session_model.unwrap_or("generate").to_string();
    let native_options = resolved_native_options(harness_root, &resolved);
    let cache_ttl = resolved_cache_ttl(harness_root, &resolved);
    let session = ProviderSession {
        session_id: "generate",
        affinity: &affinity,
        reasoning_effort: None,
        max_tokens: None,
        text_verbosity: None,
        native: native_options.as_ref(),
        cache_ttl: cache_ttl.as_deref(),
    };
    let completion = provider
        .complete_text_for_session(
            &[ChatMessage::system(system), ChatMessage::user(user)],
            0.0,
            session,
        )
        .await
        .map_err(|error| GenerateError::provider(&resolved.provider_id, error))?;
    let raw = completion.text;
    let parsed: Value = {
        let start = raw.find('{').unwrap_or(0);
        let end = raw.rfind('}').unwrap_or(raw.len());
        serde_json::from_str(&raw[start..=end]).unwrap_or(Value::Null)
    };
    let answers_in: Vec<Value> = parsed
        .get("answers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut answers: Vec<Value> = Vec::new();
    for question in questions {
        let name = question
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let kind = question.get("type").and_then(Value::as_str).unwrap_or("");
        let found = answers_in
            .iter()
            .find(|answer| answer.get("name").and_then(Value::as_str) == Some(name.as_str()));
        let error_answer = |reason: &str| json!({"type": "error", "name": name, "reason": reason});
        match (kind, found) {
            ("predicate", Some(answer)) => {
                let p = answer
                    .get("probability")
                    .and_then(Value::as_f64)
                    .and_then(clamp_probability);
                match p {
                    Some(probability) => answers.push(json!({
                        "type": "predicate", "name": name, "probability": probability,
                    })),
                    None => answers.push(error_answer("invalid probability")),
                }
            }
            ("choice", Some(answer)) => {
                let choices: Vec<Value> = question
                    .get("choices")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let allowed: Vec<String> = choices.iter().map(choice_key).collect();
                let probs_in = answer
                    .get("probabilities")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut probs: Vec<(Value, f64)> = Vec::new();
                let mut valid = true;
                for choice in &choices {
                    let key = choice_key(choice);
                    let p = probs_in
                        .iter()
                        .find(|entry| entry.get("value").is_some_and(|v| choice_key(v) == key))
                        .and_then(|entry| entry.get("probability").and_then(Value::as_f64))
                        .and_then(clamp_probability);
                    match p {
                        Some(p) => probs.push((choice.clone(), p)),
                        None => {
                            valid = false;
                            break;
                        }
                    }
                }
                if !valid {
                    answers.push(error_answer("invalid probabilities"));
                    continue;
                }
                let mut values: Vec<f64> = probs.iter().map(|(_, p)| *p).collect();
                renormalize(&mut values);
                let best = values
                    .iter()
                    .enumerate()
                    .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
                    .map(|(index, _)| index);
                let (choice_value, confidence) = match best {
                    Some(index) => (probs[index].0.clone(), values[index]),
                    None => (Value::Null, 0.0),
                };
                let probabilities: Vec<Value> = probs
                    .iter()
                    .zip(values.iter())
                    .map(|((choice, _), p)| {
                        json!({"value": choice.get("value").cloned().unwrap_or(Value::Null), "probability": p})
                    })
                    .collect();
                let _ = &allowed;
                answers.push(json!({
                    "type": "choice", "name": name,
                    "choice": choice_value.get("value").cloned().unwrap_or(choice_value),
                    "probabilities": probabilities,
                    "confidence": confidence,
                }));
            }
            ("score", Some(answer)) => {
                let levels: Vec<Value> = question
                    .get("levels")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let probs_in = answer
                    .get("probabilities")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut values: Vec<f64> = Vec::new();
                let mut valid = true;
                for (index, level) in levels.iter().enumerate() {
                    let by_value = probs_in.iter().find(|entry| {
                        entry.get("value").and_then(Value::as_i64) == Some(index as i64)
                    });
                    let by_label = probs_in.iter().find(|entry| {
                        entry.get("label").and_then(Value::as_str)
                            == level.get("label").and_then(Value::as_str)
                    });
                    let p = by_value
                        .or(by_label)
                        .and_then(|entry| entry.get("probability").and_then(Value::as_f64))
                        .and_then(clamp_probability);
                    match p {
                        Some(p) => values.push(p),
                        None => {
                            valid = false;
                            break;
                        }
                    }
                }
                if !valid || values.is_empty() {
                    answers.push(error_answer("invalid probabilities"));
                    continue;
                }
                renormalize(&mut values);
                let score: f64 = values
                    .iter()
                    .enumerate()
                    .map(|(index, p)| index as f64 * p)
                    .sum();
                let confidence = values.iter().copied().fold(0.0f64, f64::max);
                let probabilities: Vec<Value> = levels
                    .iter()
                    .zip(values.iter())
                    .enumerate()
                    .map(|(index, (level, p))| {
                        json!({
                            "value": index,
                            "label": level.get("label").cloned().unwrap_or(Value::Null),
                            "probability": p,
                        })
                    })
                    .collect();
                answers.push(json!({
                    "type": "score", "name": name,
                    "score": score,
                    "probabilities": probabilities,
                    "confidence": confidence,
                }));
            }
            _ => answers.push(error_answer("no answer returned")),
        }
    }
    Ok(json!({"answers": answers}))
}

/// Stateless text generation (upstream `generate.text`).
pub async fn text(
    harness_root: &Path,
    workspace: Option<&Path>,
    explicit_model: Option<&str>,
    session_model: Option<&str>,
    prompt: &str,
) -> Result<String, GenerateError> {
    let resolved = resolve_generate_model(
        harness_root,
        workspace,
        "chat",
        explicit_model,
        session_model,
    )?;
    let provider = build_provider(harness_root, &resolved)?;
    let affinity = session_model.unwrap_or("generate").to_string();
    let native_options = resolved_native_options(harness_root, &resolved);
    let cache_ttl = resolved_cache_ttl(harness_root, &resolved);
    let session = ProviderSession {
        session_id: "generate",
        affinity: &affinity,
        reasoning_effort: None,
        max_tokens: None,
        text_verbosity: None,
        native: native_options.as_ref(),
        cache_ttl: cache_ttl.as_deref(),
    };
    let completion = provider
        .complete_text_for_session(&[ChatMessage::user(prompt.to_string())], 0.0, session)
        .await
        .map_err(|error| GenerateError::provider(&resolved.provider_id, error))?;
    Ok(completion.text)
}

// ---------------------------------------------------------------------------
// Tools

const IMAGE_INPUT_TYPES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];
const IMAGE_EXTENSIONS: &[(&str, &str)] = &[
    ("image/png", ".png"),
    ("image/jpeg", ".jpg"),
    ("image/webp", ".webp"),
    ("image/gif", ".gif"),
];
const MAX_IMAGE_INPUT_BYTES: u64 = 20 * 1024 * 1024;

fn sniff_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF8") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

#[allow(clippy::result_large_err)]
async fn read_image_input(
    ctx: &ToolContext,
    reference: &str,
) -> Result<(Vec<u8>, String, String), ToolOutcome> {
    if let Some(url) = reference
        .strip_prefix("https://")
        .or_else(|| reference.strip_prefix("http://"))
    {
        let url = format!(
            "{}://{url}",
            reference.split("://").next().unwrap_or("https")
        );
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| ToolOutcome::err(format!("Error: image download failed: {e}")))?;
        let response = client
            .get(&url)
            .send()
            .await
            .map_err(|e| ToolOutcome::err(format!("Error: Unable to download image: {e}")))?;
        if !response.status().is_success() {
            return Err(ToolOutcome::err(format!(
                "Error: Unable to download image: HTTP {}",
                response.status()
            )));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|e| ToolOutcome::err(format!("Error: Unable to download image: {e}")))?
            .to_vec();
        if bytes.len() as u64 > MAX_IMAGE_INPUT_BYTES {
            return Err(ToolOutcome::err(
                "Error: input image is over the 20 MiB limit".to_string(),
            ));
        }
        let mime = sniff_mime(&bytes).ok_or_else(|| {
            ToolOutcome::err("Error: downloaded content is not a supported image".to_string())
        })?;
        return Ok((bytes, mime.to_string(), String::new()));
    }
    let path = if Path::new(reference).is_absolute() {
        PathBuf::from(reference)
    } else {
        ctx.workspace.join(reference)
    };
    let canonical = tokio::fs::canonicalize(&path)
        .await
        .map_err(|_| ToolOutcome::err(format!("Error: Unable to read image '{reference}'")))?;
    let workspace_canonical = tokio::fs::canonicalize(&ctx.workspace)
        .await
        .unwrap_or_else(|_| ctx.workspace.clone());
    if !canonical.starts_with(&workspace_canonical) {
        return Err(ToolOutcome::err(format!(
            "Error: input image '{reference}' is outside the workspace"
        )));
    }
    let metadata = tokio::fs::metadata(&canonical)
        .await
        .map_err(|e| ToolOutcome::err(format!("Error: {e}")))?;
    if metadata.len() > MAX_IMAGE_INPUT_BYTES {
        return Err(ToolOutcome::err(
            "Error: input image is over the 20 MiB limit".to_string(),
        ));
    }
    let bytes = tokio::fs::read(&canonical)
        .await
        .map_err(|e| ToolOutcome::err(format!("Error: {e}")))?;
    let mime = sniff_mime(&bytes).ok_or_else(|| {
        ToolOutcome::err(
            "Error: input is not a supported image (png, jpeg, webp or gif)".to_string(),
        )
    })?;
    let name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    Ok((bytes, mime.to_string(), name))
}

pub async fn generate_image_tool(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let prompt = args
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if prompt.is_empty() {
        return ToolOutcome::err("Error: prompt is required");
    }
    let model_reference = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string);
    let session_model = ctx.model.as_deref();
    // Resolve first so failures are fast (upstream resolves before reads).
    let resolved = match resolve_generate_model(
        ctx.harness_root.as_path(),
        Some(ctx.workspace.as_path()),
        "image",
        model_reference.as_deref(),
        session_model,
    ) {
        Ok(resolved) => resolved,
        Err(error) => return ToolOutcome::err(format!("Error: {}", error.message())),
    };
    // Sandbox gate for the target path (outside workspace needs approval).
    let requested_path = args.get("path").and_then(Value::as_str).map(str::to_string);
    // Upstream `ImageAspect` pattern: width:height, no signs/exponents.
    let aspect = args
        .get("aspect")
        .and_then(Value::as_str)
        .map(str::to_string);
    if let Some(aspect) = &aspect
        && !valid_image_aspect(aspect)
    {
        return ToolOutcome::err(format!(
            "Error: Invalid aspect \"{aspect}\". Use \"width:height\", such as \"16:9\" or \"1:1\"."
        ));
    }
    let resolution = args
        .get("resolution")
        .and_then(Value::as_str)
        .map(str::to_string);
    if let Some(path_text) = &requested_path {
        let target = if Path::new(path_text).is_absolute() {
            PathBuf::from(path_text)
        } else {
            ctx.workspace.join(path_text)
        };
        let parent = target
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| ctx.workspace.clone());
        let parent_ok = parent == ctx.workspace || parent.starts_with(&ctx.workspace);
        if !parent_ok
            && stark_sandbox::SandboxProfile::from_env(&ctx.workspace).approval
                == stark_sandbox::ApprovalPolicy::Never
        {
            return ToolOutcome::err(
                "Error: saving outside the workspace requires approval, but approval policy is 'never'"
                    .to_string(),
            );
        }
    }
    let mut images: Vec<(Vec<u8>, String, String)> = Vec::new();
    if let Some(list) = args.get("images").and_then(Value::as_array) {
        if list.len() > 16 {
            return ToolOutcome::err("Error: at most 16 input images".to_string());
        }
        for entry in list {
            let Some(reference) = entry.as_str() else {
                return ToolOutcome::err("Error: images must be strings".to_string());
            };
            match read_image_input(ctx, reference).await {
                Ok(image) => {
                    if !IMAGE_INPUT_TYPES.contains(&image.1.as_str()) {
                        return ToolOutcome::err(format!(
                            "Error: unsupported input image type {}",
                            image.1
                        ));
                    }
                    images.push(image);
                }
                Err(outcome) => return outcome,
            }
        }
    }
    let provider = match build_provider(ctx.harness_root.as_path(), &resolved) {
        Ok(provider) => provider,
        Err(error) => return ToolOutcome::err(format!("Error: {}", error.message())),
    };
    let size = aspect_size(aspect.as_deref(), resolution.as_deref());
    let generated = provider
        .generate_image_for(&resolved.canonical_id, prompt, &images, 1, size.as_deref())
        .await;
    let generated = match generated {
        Ok(generated) => generated,
        Err(error) => {
            return ToolOutcome::err(format!(
                "Error: Unable to generate image with {}/{}: {error}",
                resolved.provider_id, resolved.canonical_id
            ));
        }
    };
    // Save with real-format extension (upstream stem + sibling suffixes).
    let stem: PathBuf = match &requested_path {
        Some(path_text) => {
            let target = if Path::new(path_text).is_absolute() {
                PathBuf::from(path_text)
            } else {
                ctx.workspace.join(path_text)
            };
            target.with_extension("")
        }
        None => ctx
            .workspace
            .join(".deep_agents")
            .join("images")
            .join(format!("image-{}", uuid::Uuid::new_v4().simple())),
    };
    let mut saved: Vec<String> = Vec::new();
    for (index, (bytes, mime)) in generated.iter().enumerate() {
        let ext = IMAGE_EXTENSIONS
            .iter()
            .find(|(kind, _)| kind == &mime.as_str())
            .map(|(_, ext)| *ext)
            .unwrap_or(".png");
        let suffix = if index == 0 {
            String::new()
        } else {
            format!("-{index}")
        };
        let file = PathBuf::from(format!("{}{suffix}{ext}", stem.display()));
        if let Err(error) = tokio::fs::create_dir_all(file.parent().unwrap_or(&ctx.workspace)).await
        {
            return ToolOutcome::err(format!("Error: saving image failed: {error}"));
        }
        if let Err(error) = tokio::fs::write(&file, bytes).await {
            return ToolOutcome::err(format!("Error: saving image failed: {error}"));
        }
        saved.push(file.to_string_lossy().to_string());
    }
    let model_ref = format!("{}/{}", resolved.provider_id, resolved.canonical_id);
    let body = if saved.len() == 1 {
        format!(
            "Image request finished. Saved image: {} ({model_ref}).\nUse the read tool on this path to view the image.",
            saved[0]
        )
    } else {
        format!(
            "Image request finished. Saved {} images: {} ({model_ref}).\nUse the read tool on these paths to view the images.",
            saved.len(),
            saved.join(", ")
        )
    };
    ToolOutcome::ok(body).with_metadata(json!({
        "path": stem.to_string_lossy(),
        "model": model_ref,
        "saved": saved,
    }))
}

pub async fn classify_tool(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let input_value = match args.get("input") {
        Some(value) => value.clone(),
        None => return ToolOutcome::err("Error: input is required"),
    };
    let parts: Vec<Value> = match &input_value {
        Value::String(text) => vec![json!({"type": "text", "text": text})],
        Value::Array(items) => items.clone(),
        Value::Object(object) => {
            if object.get("type").and_then(Value::as_str) == Some("text")
                || object.get("type").and_then(Value::as_str) == Some("json")
                || object.get("type").and_then(Value::as_str) == Some("file")
            {
                vec![input_value.clone()]
            } else {
                vec![json!({"type": "json", "value": input_value})]
            }
        }
        other => vec![json!({"type": "json", "value": other})],
    };
    // Keep only text/json parts (upstream classify input contract).
    let parts: Vec<Value> = parts
        .into_iter()
        .filter(|part| {
            matches!(
                part.get("type").and_then(Value::as_str),
                Some("text") | Some("json")
            )
        })
        .collect();
    if parts.is_empty() {
        return ToolOutcome::err("Error: input must contain a text or json part");
    }
    let Some(questions) = args.get("questions").and_then(Value::as_array) else {
        return ToolOutcome::err("Error: questions are required");
    };
    if questions.is_empty() {
        return ToolOutcome::err("Error: questions must not be empty");
    }
    let names: std::collections::HashSet<&str> = questions
        .iter()
        .filter_map(|q| q.get("name").and_then(Value::as_str))
        .collect();
    if names.len() != questions.len() {
        return ToolOutcome::err("Error: question names must be unique");
    }
    let session_model = ctx.model.as_deref();
    match decisions(
        ctx.harness_root.as_path(),
        Some(ctx.workspace.as_path()),
        args.get("model").and_then(Value::as_str),
        session_model,
        &parts,
        questions,
    )
    .await
    {
        Ok(result) => {
            let summary: Vec<String> = result["answers"]
                .as_array()
                .map(|answers| {
                    answers
                        .iter()
                        .map(|answer| {
                            let name = answer.get("name").and_then(Value::as_str).unwrap_or("?");
                            match answer.get("type").and_then(Value::as_str) {
                                Some("predicate") => format!(
                                    "{name}: true with probability {:.2}",
                                    answer
                                        .get("probability")
                                        .and_then(Value::as_f64)
                                        .unwrap_or(0.0)
                                ),
                                Some("choice") => format!(
                                    "{name}: {} (confidence {:.2})",
                                    answer["choice"],
                                    answer
                                        .get("confidence")
                                        .and_then(Value::as_f64)
                                        .unwrap_or(0.0)
                                ),
                                Some("score") => format!(
                                    "{name}: score {:.2} (confidence {:.2})",
                                    answer.get("score").and_then(Value::as_f64).unwrap_or(0.0),
                                    answer
                                        .get("confidence")
                                        .and_then(Value::as_f64)
                                        .unwrap_or(0.0)
                                ),
                                _ => format!(
                                    "{name}: no answer ({})",
                                    answer
                                        .get("reason")
                                        .and_then(Value::as_str)
                                        .unwrap_or("error")
                                ),
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            ToolOutcome::ok(summary.join("\n")).with_metadata(result)
        }
        Err(error) => ToolOutcome::err(format!("Error: {}", error.message())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_providers(dir: &Path) {
        let config_dir = dir.join(".deep_agents").join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("providers.json"),
            json!({
                "version": 1,
                "active": "main",
                "providers": {
                    "main": {
                        "kind": "openai-compatible",
                        "base_url": "https://example.invalid/v1",
                        "models": {
                            "chatty": {"id": "chat-1", "label": "Chat"},
                            "painter": {"id": "img-1", "label": "Painter", "type": "image"},
                            "whisperer": {"id": "tr-1", "label": "Whisper", "type": "transcription"},
                            "speaker": {"id": "tts-1", "label": "Speaker", "type": "speech"}
                        },
                        "default_model": "chatty"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn resolution_kinds_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        write_providers(dir.path());
        // Explicit image model.
        let resolved =
            resolve_generate_model(dir.path(), None, "image", Some("main/img-1"), None).unwrap();
        assert_eq!(resolved.canonical_id, "img-1");
        // Bare id search across providers.
        let resolved =
            resolve_generate_model(dir.path(), None, "transcription", Some("tr-1"), None).unwrap();
        assert_eq!(resolved.provider_id, "main");
        // Wrong kind is Unsupported, missing is ModelNotFound.
        let wrong = resolve_generate_model(dir.path(), None, "image", Some("main/chat-1"), None)
            .unwrap_err();
        assert!(
            matches!(wrong, GenerateError::Unsupported { .. }),
            "{wrong:?}"
        );
        let missing =
            resolve_generate_model(dir.path(), None, "image", Some("main/nope"), None).unwrap_err();
        assert!(matches!(missing, GenerateError::ModelNotFound { .. }));
        // Session provider preference finds image model by kind.
        let resolved =
            resolve_generate_model(dir.path(), None, "image", None, Some("main/chat-1")).unwrap();
        assert_eq!(resolved.canonical_id, "img-1");
        assert!(catalog_has_kind(dir.path(), "image"));
        assert!(!catalog_has_kind(dir.path(), "video"));
        // Speech models resolve by the "speech" kind like the others.
        let resolved =
            resolve_generate_model(dir.path(), None, "speech", Some("main/tts-1"), None).unwrap();
        assert_eq!(resolved.canonical_id, "tts-1");
        assert!(catalog_has_kind(dir.path(), "speech"));
        let wrong = resolve_generate_model(dir.path(), None, "speech", Some("main/chat-1"), None)
            .unwrap_err();
        assert!(
            matches!(wrong, GenerateError::Unsupported { .. }),
            "{wrong:?}"
        );
    }

    #[test]
    fn speech_media_types_and_request_body() {
        // Upstream core speechTypes mapping (opus rides audio/ogg).
        assert_eq!(speech_media_type(None), "audio/mpeg");
        assert_eq!(speech_media_type(Some("mp3")), "audio/mpeg");
        assert_eq!(speech_media_type(Some("wav")), "audio/wav");
        assert_eq!(speech_media_type(Some("pcm")), "audio/pcm");
        assert_eq!(speech_media_type(Some("opus")), "audio/ogg");
        assert_eq!(speech_media_type(Some("aac")), "audio/aac");
        assert_eq!(speech_media_type(Some("flac")), "audio/flac");
        assert_eq!(speech_media_type(Some("xyz")), "application/octet-stream");

        let body = speech_request_body(
            "tts-1",
            "hello",
            Some("alloy"),
            Some("wav"),
            Some(1.25),
            Some("en"),
            Some("say it warmly"),
            Some(&json!({"stream_format": "audio", "extra": 1})),
        );
        assert_eq!(
            body,
            json!({
                "model": "tts-1",
                "input": "hello",
                "voice": "alloy",
                "instructions": "say it warmly",
                "response_format": "wav",
                "speed": 1.25,
                "language": "en",
                "stream_format": "audio",
                "extra": 1,
            })
        );
        // Unset optionals are omitted (provider defaults apply).
        let minimal = speech_request_body("tts-1", "hello", None, None, None, None, None, None);
        assert_eq!(minimal, json!({"model": "tts-1", "input": "hello"}));
    }

    #[tokio::test]
    async fn speech_rejects_bad_input_and_missing_base_url() {
        let dir = tempfile::tempdir().unwrap();
        write_providers(dir.path());
        // Validation rejects before any provider call.
        let empty = speech(
            dir.path(),
            None,
            None,
            None,
            "",
            None,
            None,
            None,
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&empty, GenerateError::Invalid { field: Some(f), .. } if f == "text"),
            "{empty:?}"
        );
        let stamps = speech(
            dir.path(),
            None,
            None,
            None,
            "hello",
            None,
            None,
            None,
            None,
            None,
            true,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&stamps, GenerateError::Invalid { field: Some(f), .. } if f == "timestamps"),
            "{stamps:?}"
        );
        // Unknown formats are not rejected at the protocol layer
        // (upstream types `format` as a plain string; the media type
        // falls back to application/octet-stream).
        assert_eq!(speech_media_type(Some("xyz")), "application/octet-stream");

        // A speech model on a provider without base_url fails typed
        // (unavailable) instead of posting to a relative URL.
        let config_dir = dir.path().join(".deep_agents").join("config");
        std::fs::write(
            config_dir.join("providers.json"),
            json!({
                "version": 1,
                "active": "native",
                "providers": {
                    "native": {
                        "kind": "native",
                        "models": {
                            "speaker": {"id": "tts-1", "label": "Speaker", "type": "speech"}
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let unavailable = speech(
            dir.path(),
            None,
            Some("native/tts-1"),
            None,
            "hello",
            None,
            None,
            None,
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(unavailable, GenerateError::Unavailable { .. }),
            "{unavailable:?}"
        );
    }

    #[tokio::test]
    async fn generate_text_and_decisions_forward_model_native_options() {
        use axum::body::Body;
        use axum::http::header;
        use axum::response::Response;
        use axum::routing::post;
        use axum::{Json, Router};
        use std::sync::{Arc, Mutex};

        async fn handler(
            axum::extract::State(seen): axum::extract::State<Arc<Mutex<Vec<Value>>>>,
            Json(body): Json<Value>,
        ) -> Response {
            seen.lock().unwrap().push(body);
            let text =
                r#"{"answers":[{"name":"q","answer":{"type":"predicate","probability":0.5}}]}"#;
            let frames = [
                json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude-opus-5","stop_reason":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":2}}),
                json!({"type":"message_stop"}),
            ];
            let mut payload = String::new();
            for frame in frames {
                payload.push_str(&format!(
                    "event: {}\ndata: {}\n\n",
                    frame["type"].as_str().unwrap(),
                    frame
                ));
            }
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(payload))
                .unwrap()
        }

        let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let captured = seen.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/messages", post(handler))
                    .with_state(captured),
            )
            .await
            .unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".deep_agents").join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("providers.json"),
            json!({
                "version": 1,
                "active": "claude",
                "providers": {
                    "claude": {
                        "kind": "anthropic",
                        "label": "Claude",
                        "base_url": format!("http://{address}"),
                        "key_env": "STARK_TEST_GENERATE_KEY",
                        "default_model": "claude-opus-5",
                        "models": {
                            "claude-opus-5": {
                                "id": "claude-opus-5",
                                "settings": {"thinking": {"type": "adaptive", "display": "summarized"}},
                                "variants": [{
                                    "id": "fast",
                                    "settings": {"thinking": {"type": "disabled"}}
                                }]
                            }
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let secrets = dir.path().join(".deep_agents").join("secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        std::fs::write(
            secrets.join("provider_keys.json"),
            json!({
                "version": 1,
                "providers": {
                    "claude": {
                        "active": "test",
                        "keys": [{"id": "test", "label": "Test", "secret": "test-key", "created_ms": 0}]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let resolved = resolve_generate_model(
            dir.path(),
            None,
            "chat",
            Some("claude/claude-opus-5#fast"),
            None,
        )
        .unwrap();
        assert_eq!(resolved.variant.as_deref(), Some("fast"));
        let reply = text(
            dir.path(),
            None,
            Some("claude/claude-opus-5#fast"),
            None,
            "hello",
        )
        .await
        .unwrap();
        assert!(reply.contains("predicate"), "{reply}");
        let answers = decisions(
            dir.path(),
            None,
            Some("claude/claude-opus-5"),
            None,
            &[json!({"type": "text", "text": "evidence"})],
            &[json!({"name": "q", "type": "predicate"})],
        )
        .await
        .unwrap();
        assert_eq!(answers["answers"][0]["name"], json!("q"));

        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert_eq!(requests[0]["thinking"], json!({"type": "disabled"}));
        assert!(
            requests[0].get("output_config").is_none(),
            "{}",
            requests[0]
        );
        assert_eq!(
            requests[1]["thinking"],
            json!({"type": "adaptive", "display": "summarized"})
        );
    }

    #[test]
    fn probability_helpers() {
        assert_eq!(clamp_probability(1.5), Some(1.0));
        assert_eq!(clamp_probability(-0.5), Some(0.0));
        assert_eq!(clamp_probability(f64::NAN), None);
        let mut values = vec![2.0, 2.0];
        renormalize(&mut values);
        assert_eq!(values, vec![0.5, 0.5]);
        let mut zeros = vec![0.0, 0.0];
        renormalize(&mut zeros);
        assert_eq!(zeros, vec![0.5, 0.5]);
    }
}
