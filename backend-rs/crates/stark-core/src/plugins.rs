//! Internal plugin ports — upstream `packages/core/src/plugin/*`
//! (`optimize`, `verbosity`, `identity`, `goal`, `warming`,
//! `home-memory`, `fork-notice`) executed as Rust built-ins behind
//! this host module.
//!
//! The host mirrors the upstream shapes that the run loop can honor:
//! `context`/`compaction`/`generate` hooks mutate the system part 0
//! (optimize), splice part 1 (identity), set request options
//! (verbosity); `experimental.step` records the durable hidden goal
//! reminder after compaction, and `experimental.idle` runs the goal
//! judge loop when the loop would go idle.
//! Plugin registration order follows upstream `internal.ts` `pre`:
//! goal state (storage only), optimize ×4, verbosity, identity.
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/plugin/):
//! - External JS plugins load in `stark-js-host` (QuickJS); this
//!   module holds the compiled-in builtin plugins. The async-load
//!   law applies trivially to the built-ins: they are registered
//!   before the first run, so session entry points never wait.
//! - Goal judge background shells merge this session's job-registry
//!   shell jobs with the legacy shell store; the idle hook also
//!   checks job-registry subagent/image/video/codemode work plus own
//!   child runs. The wait-limit timer arms when execution succeeds.
//! - Warming pings are single-message generations (no session
//!   context) and the cache-miss stop is skipped: Stark's usage
//!   carries cache reads (`cached_tokens`) but no cache-write count.
//! - Home-memory maintenance chats are identified by title + state
//!   ids (Stark chats have no metadata/archive column); prompts are
//!   admitted to the inbox queue and run via the inbox loop.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use stark_providers::{ChatMessage, ProviderSession};
use stark_store::ChatStore;

use crate::RunContext;
use crate::history::{Entry, EntryKind};
use crate::rollout_trace;

// ---------------------------------------------------------------------------
// Model resolution (upstream OptimizePlugin.resolveModel + Model.Info)

/// `provider/model#variant` parsed from a Stark model string.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelRefParts {
    pub provider_id: String,
    pub id: String,
    pub variant: Option<String>,
}

pub fn parse_model_ref(model: &str) -> ModelRefParts {
    let (main, variant) = match model.split_once('#') {
        Some((main, variant)) if !variant.is_empty() => (main, Some(variant.to_string())),
        _ => (model, None),
    };
    match main.split_once('/') {
        Some((provider, id)) => ModelRefParts {
            provider_id: provider.to_string(),
            id: id.to_string(),
            variant,
        },
        None => ModelRefParts {
            provider_id: String::new(),
            id: main.to_string(),
            variant,
        },
    }
}

/// The subset of upstream `Model.Info` the prompt plugins read.
#[derive(Clone, Debug, Default)]
pub struct ModelInfoLite {
    pub name: String,
    pub model_id: String,
    pub family: Option<String>,
    pub package: Option<String>,
    pub settings_text_verbosity: Option<String>,
    pub variant_text_verbosity: Option<String>,
    pub cache_ttl: Option<String>,
    pub cache_warming: Option<Value>,
    /// Upstream `model.options.native` resolved from model + variant settings.
    pub native_options: Option<Value>,
    /// Resolved `settings.compaction.type` (provider -> model -> variant).
    pub compaction: Option<String>,
    /// Upstream catalog/model-config pricing entries.
    pub cost: Vec<stark_config::ModelCostSpec>,
}

/// Provider connection settings that live on provider config rather than in
/// the flat `native` provider options (upstream `Provider.modelSettings` +
/// the provider package bind destructuring).
const PROVIDER_ONLY_SETTINGS: &[&str] = &[
    // Provider.Settings fields OpenCode reads itself (`Provider.nativeSettings`).
    "timeout",
    "headerTimeout",
    "chunkTimeout",
    "compaction",
    "cache",
    "transport",
    "encoding",
    "tls",
    // Connection/package keys destructured before `model.options.native`.
    "apiKey",
    "baseURL",
    "headers",
    "body",
    "native",
    "providerOptions",
    "authToken",
    "extraBody",
    // AI SDK-only settings dropped before loading a native package.
    "logitBias",
    "systemMessageMode",
    "forceReasoning",
    "sendReasoning",
    "structuredOutputMode",
    "toolStreaming",
    "threshold",
    "retrievalConfig",
    "searchParameters",
    "includeUsage",
    "name",
    "strictJsonSchema",
    "structuredOutputs",
    "supportsStructuredOutputs",
];

fn settings_object(settings: Option<&Value>, omit_cache: bool) -> Option<Map<String, Value>> {
    let object = settings?.as_object()?;
    let mut filtered = Map::new();
    for (key, value) in object {
        if PROVIDER_ONLY_SETTINGS.contains(&key.as_str()) {
            continue;
        }
        if omit_cache && key == "cache" {
            continue;
        }
        filtered.insert(key.clone(), value.clone());
    }
    Some(filtered)
}

fn merge_native_objects(base: &mut Map<String, Value>, overlay: &Map<String, Value>) {
    for (key, right) in overlay {
        match (base.get_mut(key), right) {
            (Some(Value::Object(left)), Value::Object(right_object)) => {
                merge_native_objects(left, right_object);
            }
            _ => {
                base.insert(key.clone(), right.clone());
            }
        }
    }
}

fn model_native_options(model: &stark_config::ModelSpec, variant: Option<&str>) -> Option<Value> {
    let mut merged = settings_object(model.settings.as_ref(), false).unwrap_or_default();
    if let Some(variant) = variant
        && let Some(spec) = model.variants.iter().find(|item| item.id == variant)
        && let Some(overlay) = settings_object(spec.settings.as_ref(), true)
    {
        merge_native_objects(&mut merged, &overlay);
    }
    (!merged.is_empty()).then_some(Value::Object(merged))
}

fn settings_compaction(settings: Option<&Value>) -> Option<String> {
    settings
        .and_then(|value| value.get("compaction"))
        .and_then(|value| value.get("type"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn settings_text_verbosity(settings: Option<&Value>) -> Option<String> {
    settings
        .and_then(|value| value.get("textVerbosity"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

pub fn resolve_model_info(harness_root: &Path, parts: &ModelRefParts) -> ModelInfoLite {
    let file = stark_config::ConfigStore::open(harness_root).providers();
    if let Some(spec) = file.providers.get(&parts.provider_id) {
        for model in spec.models.values() {
            if model.matches(&parts.id) || model.id == parts.id {
                let settings = model.settings.as_ref();
                let variant_settings = parts.variant.as_ref().and_then(|variant| {
                    model
                        .variants
                        .iter()
                        .find(|item| item.id == *variant)
                        .map(|item| item.settings.as_ref())
                });
                let variant_tv = variant_settings.and_then(settings_text_verbosity);
                let cache = settings.and_then(|value| value.get("cache"));
                let compaction = variant_settings
                    .and_then(settings_compaction)
                    .or_else(|| settings_compaction(settings))
                    .or_else(|| settings_compaction(spec.settings.as_ref()));
                return ModelInfoLite {
                    name: if model.label.is_empty() {
                        model.id.clone()
                    } else {
                        model.label.clone()
                    },
                    model_id: model.id.clone(),
                    family: model.family.clone(),
                    package: model.package.clone(),
                    settings_text_verbosity: settings_text_verbosity(settings),
                    variant_text_verbosity: variant_tv,
                    cache_ttl: cache
                        .and_then(|value| value.get("ttl"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    cache_warming: cache.and_then(|value| value.get("warming")).cloned(),
                    native_options: model_native_options(model, parts.variant.as_deref()),
                    compaction,
                    cost: model.cost.clone(),
                };
            }
        }
    }
    // Upstream fallback: Model.Info.default(providerID, id) — name = id,
    // no package/settings.
    ModelInfoLite {
        name: parts.id.clone(),
        model_id: parts.id.clone(),
        ..ModelInfoLite::default()
    }
}

/// Resolve model info for a `provider/model#variant` or bare model id,
/// falling back to the session provider when the model string is bare.
pub fn resolve_model_info_for(
    harness_root: &Path,
    model: &str,
    fallback_provider: &str,
) -> ModelInfoLite {
    let mut parts = parse_model_ref(model);
    if parts.provider_id.is_empty() && !fallback_provider.trim().is_empty() {
        parts.provider_id = fallback_provider.trim().to_string();
    }
    resolve_model_info(harness_root, &parts)
}

/// Resolved upstream `native` provider options for a model string.
pub fn resolve_native_options(
    harness_root: &Path,
    model: &str,
    fallback_provider: &str,
) -> Option<Value> {
    resolve_model_info_for(harness_root, model, fallback_provider).native_options
}

/// Resolved upstream `native` provider options for separate provider/model ids.
pub fn resolve_native_options_for(
    harness_root: &Path,
    provider_id: &str,
    model_id: &str,
    variant: Option<&str>,
) -> Option<Value> {
    resolve_model_info(
        harness_root,
        &ModelRefParts {
            provider_id: provider_id.to_string(),
            id: model_id.to_string(),
            variant: variant.map(str::to_string),
        },
    )
    .native_options
}

/// Resolved upstream model prompt-cache lifetime (`model.cache.ttl`) for
/// separate provider/model ids.
pub fn resolve_cache_ttl(
    harness_root: &Path,
    provider_id: &str,
    model_id: &str,
    variant: Option<&str>,
) -> Option<String> {
    resolve_model_info(
        harness_root,
        &ModelRefParts {
            provider_id: provider_id.to_string(),
            id: model_id.to_string(),
            variant: variant.map(str::to_string),
        },
    )
    .cache_ttl
}

/// Resolved upstream model prompt-cache lifetime for a
/// `provider/model#variant` or bare model id.
pub fn resolve_cache_ttl_for(
    harness_root: &Path,
    model: &str,
    fallback_provider: &str,
) -> Option<String> {
    resolve_model_info_for(harness_root, model, fallback_provider).cache_ttl
}

// ---------------------------------------------------------------------------
// Optimize plugin (opencode.prompt.openai/anthropic/arcee/meta)

const PROMPT_GPT: &str = include_str!("plugins/gpt.txt");
const PROMPT_GPT_6_2: &str = include_str!("plugins/gpt-6.2.txt");
const PROMPT_GPT_ASTRA: &str = include_str!("plugins/gpt-astra.txt");
const PROMPT_GPT_ASTRA_6_3: &str = include_str!("plugins/gpt-astra-6.3.txt");
const PROMPT_ANTHROPIC: &str = include_str!("plugins/anthropic.txt");
const PROMPT_META: &str = include_str!("plugins/meta.txt");
const PROMPT_META_EMBER: &str = include_str!("plugins/meta-ember.txt");
const PROMPT_KIMI: &str = include_str!("plugins/kimi.txt");
const PROMPT_TRINITY: &str = include_str!("plugins/trinity.txt");

const GPT_6_2_PREFIXES: &[&str] = &[
    "gpt-6.2",
    "gpt-6-2",
    "gpt-62",
    "gpt-latest",
    "gpt-sol-latest",
    "gpt-terra-latest",
];

/// Upstream `ModelMatch` consumed by the optimize rules (id, display name
/// and catalog family). The family takes precedence for Kimi ids that do not
/// spell "kimi" (e.g. `k3.1-pro` with family `kimi-pro`).
#[derive(Clone, Copy, Debug)]
pub struct OptimizeModel<'a> {
    pub id: &'a str,
    pub name: Option<&'a str>,
    pub family: Option<&'a str>,
}

#[derive(Clone, Copy)]
enum OptimizeMode {
    Override,
    Append,
    AfterFirstLine,
}

fn openai_optimize(model: OptimizeModel<'_>) -> Option<(&'static str, OptimizeMode)> {
    let id = model.id.to_lowercase();
    if id.contains("gpt-astra-latest") {
        return Some((PROMPT_GPT_ASTRA_6_3, OptimizeMode::Override));
    }
    if GPT_6_2_PREFIXES.iter().any(|prefix| id.contains(prefix)) {
        return Some((PROMPT_GPT_6_2, OptimizeMode::Override));
    }
    if !id.contains("gpt") {
        return None;
    }
    if !id.contains("astra") {
        return Some((PROMPT_GPT, OptimizeMode::Override));
    }
    let pattern = regex::Regex::new(r"gpt-(\d)(?:[.-]?(\d+))?-astra\b").expect("optimize regex");
    let Some(captures) = pattern.captures(&id) else {
        return Some((PROMPT_GPT_ASTRA, OptimizeMode::Override));
    };
    let major: u32 = captures
        .get(1)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0);
    let minor: u32 = captures
        .get(2)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0);
    if major > 6 || (major == 6 && minor >= 3) {
        Some((PROMPT_GPT_ASTRA_6_3, OptimizeMode::Override))
    } else {
        Some((PROMPT_GPT_ASTRA, OptimizeMode::Override))
    }
}

fn optimize_rules(model: OptimizeModel<'_>) -> Vec<(&'static str, OptimizeMode)> {
    let id = model.id.to_lowercase();
    let mut rules = Vec::new();
    // opencode.prompt.openai (override)
    if let Some(rule) = openai_optimize(model) {
        rules.push(rule);
    }
    // opencode.prompt.anthropic (append)
    if id.contains("claude") {
        rules.push((PROMPT_ANTHROPIC, OptimizeMode::Append));
    }
    // opencode.prompt.arcee (override)
    if id.contains("trinity") {
        rules.push((PROMPT_TRINITY, OptimizeMode::Override));
    }
    // opencode.prompt.meta: Muse Ember inserts after the opening line,
    // then the generic Muse prompt appends.
    if id.contains("muse-ember") {
        rules.push((PROMPT_META_EMBER, OptimizeMode::AfterFirstLine));
    }
    if id.contains("muse") {
        rules.push((PROMPT_META, OptimizeMode::Append));
    }
    // opencode.prompt.kimi (append): catalogued models decide by family
    // alone; the id/name fallback only covers uncatalogued models.
    if let Some(family) = model.family.filter(|family| !family.is_empty()) {
        if family.to_lowercase().starts_with("kimi") {
            rules.push((PROMPT_KIMI, OptimizeMode::Append));
        }
    } else {
        let haystack = format!("{} {}", model.id, model.name.unwrap_or("")).to_lowercase();
        if haystack.contains("kimi") {
            rules.push((PROMPT_KIMI, OptimizeMode::Append));
        }
    }
    rules
}

fn combine_optimize(text: String, rendered: &str, mode: OptimizeMode) -> String {
    match mode {
        OptimizeMode::Override => rendered.to_string(),
        OptimizeMode::Append => format!("{text}\n\n{rendered}"),
        OptimizeMode::AfterFirstLine => {
            let Some(newline) = text.find('\n') else {
                return format!("{text}\n\n{rendered}");
            };
            let head = &text[..newline];
            let tail = text[newline + 1..].trim_start_matches('\n');
            if tail.is_empty() {
                format!("{head}\n\n{rendered}")
            } else {
                format!("{head}\n\n{}\n\n{tail}", rendered.trim_end())
            }
        }
    }
}

/// Pure mirror of the optimize prompt hooks (`OptimizePlugin.apply`):
/// folds each matching template over `base` in registration order.
/// Skipped entirely when the agent defines its own system text
/// (upstream checks `agent.system`).
pub fn apply_optimize(base: &str, model: OptimizeModel<'_>, tool_names: &[String]) -> String {
    let mut text = base.to_string();
    for (template, mode) in optimize_rules(model) {
        let rendered = crate::prompt::render_system_prompt(template, tool_names);
        text = combine_optimize(text, &rendered, mode);
    }
    text
}

// ---------------------------------------------------------------------------
// Identity plugin (opencode.prompt.identity)

pub fn identity_part(info: &ModelInfoLite, parts: &ModelRefParts) -> String {
    [
        "# Your Model".to_string(),
        format!("- Name: {}", info.name),
        format!("- Provider ID: {}", parts.provider_id),
        format!("- Model ID: {}", parts.id),
    ]
    .join("\n")
}

// ---------------------------------------------------------------------------
// Verbosity plugin (opencode.prompt.verbosity)

const VERBOSITY_DIRECT: &[&str] = &[
    "@opencode/ai/providers/openai",
    "@opencode/ai/providers/openai/responses",
    "@opencode/ai/providers/azure",
    "@opencode/ai/providers/azure/responses",
];
const VERBOSITY_GATEWAYS: &[&str] = &[
    "@opencode/ai/providers/cloudflare-ai-gateway",
    "@opencode/ai/providers/vercel-ai-gateway",
    "@ai-sdk/gateway",
];

fn openai_model_id(info: &ModelInfoLite) -> Option<String> {
    let id = info.model_id.to_lowercase();
    let package = info.package.as_deref().unwrap_or("");
    if VERBOSITY_DIRECT.contains(&package) {
        return Some(id);
    }
    if package == "@opencode/ai/providers/amazon-bedrock/mantle/responses"
        && let Some(rest) = id.strip_prefix("openai.")
    {
        return Some(rest.to_string());
    }
    if VERBOSITY_GATEWAYS.contains(&package)
        && let Some(rest) = id.strip_prefix("openai/")
    {
        return Some(rest.to_string());
    }
    None
}

fn supports_verbosity(id: &str) -> bool {
    if id.contains("gpt-6") {
        return true;
    }
    if id.contains("-chat") || id.contains("-image") {
        return false;
    }
    gpt5_minor_supported(id) || gpt5_supported(id)
}

/// `(?:^|[/.])gpt-5\.[1-6](?:[.:-]|$)`
fn gpt5_minor_supported(id: &str) -> bool {
    let bytes = id.as_bytes();
    let mut i = 0;
    while i + 7 <= bytes.len() {
        let at_boundary = i == 0 || matches!(bytes[i - 1], b'/' | b'.');
        if at_boundary && &id[i..i + 5] == "gpt-5" && bytes[i + 5] == b'.' {
            let digit = bytes[i + 6];
            if (b'1'..=b'6').contains(&digit) {
                let after = i + 7;
                if after >= bytes.len() || matches!(bytes[after], b'.' | b':' | b'-') {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

/// `(?:^|[/.])gpt-5(?:-(?:mini|nano)(?:[.:-]|$)|$)`
fn gpt5_supported(id: &str) -> bool {
    let bytes = id.as_bytes();
    let mut i = 0;
    while i + 5 <= bytes.len() {
        let at_boundary = i == 0 || matches!(bytes[i - 1], b'/' | b'.');
        if at_boundary && &id[i..i + 5] == "gpt-5" {
            let rest = &id[i + 5..];
            if rest.is_empty() {
                return true;
            }
            for suffix in ["-mini", "-nano"] {
                if let Some(after) = rest.strip_prefix(suffix)
                    && (after.is_empty() || matches!(after.as_bytes()[0], b'.' | b':' | b'-'))
                {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

/// The verbosity option the plugin sets for this request, if any.
pub fn verbosity_for(info: &ModelInfoLite) -> Option<&'static str> {
    if info.settings_text_verbosity.is_some() {
        return None;
    }
    if info.variant_text_verbosity.is_some() {
        return None;
    }
    let id = openai_model_id(info)?;
    if supports_verbosity(&id) {
        Some("low")
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Goal plugin (opencode.goal)

pub const GOAL_PLUGIN_ID: &str = "opencode.goal";
const GOAL_PREFIX: &str = "session:";
pub const GOAL_MAX_OBJECTIVE: usize = 4_000;
pub const GOAL_MAX_ROUNDS: i64 = 50;
pub const GOAL_MAX_STALLS: i64 = 3;
const GOAL_USAGE: &str = "Usage: /goal <objective> | pause | resume | clear";

const GOAL_KICKOFF: &str = include_str!("plugins/kickoff.txt");
const GOAL_CONTINUATION: &str = include_str!("plugins/continuation.txt");
const GOAL_JUDGE: &str = include_str!("plugins/judge.txt");
const GOAL_REMINDER: &str = include_str!("plugins/reminder.txt");

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GoalState {
    pub id: String,
    pub objective: String,
    pub status: String, // active | paused | complete
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub rounds: i64,
    #[serde(rename = "maxRounds")]
    pub max_rounds: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stalls: Option<i64>,
    pub boot: String,
    #[serde(rename = "updatedAt")]
    pub updated_at: i64,
}

fn goal_boot() -> &'static str {
    static BOOT: OnceLock<String> = OnceLock::new();
    BOOT.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

pub async fn goal_read(store: &ChatStore, session_id: &str) -> Option<GoalState> {
    let value = store
        .plugin_kv_get(GOAL_PLUGIN_ID, &format!("{GOAL_PREFIX}{session_id}"))
        .await
        .ok()
        .flatten()?;
    serde_json::from_value(value).ok()
}

async fn goal_write(store: &ChatStore, session_id: &str, goal: Option<&GoalState>) {
    let key = format!("{GOAL_PREFIX}{session_id}");
    match goal {
        Some(goal) => {
            let _ = store
                .plugin_kv_set(
                    GOAL_PLUGIN_ID,
                    &key,
                    &serde_json::to_value(goal).unwrap_or(Value::Null),
                )
                .await;
        }
        None => {
            let _ = store.plugin_kv_remove(GOAL_PLUGIN_ID, &key).await;
        }
    }
    // Clients follow `changed` (upstream Goal.Definition event).
    emit_rpc_event(
        GOAL_PLUGIN_ID,
        "changed",
        json!({
            "sessionID": session_id,
            "goal": goal.and_then(|goal| serde_json::to_value(goal).ok()).unwrap_or(Value::Null),
        }),
    );
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Keep the stored revision increasing even when pause and resume happen
/// in the same millisecond (upstream `updatedAt`).
fn goal_next_updated_at(goal: &GoalState) -> i64 {
    now_ms().max(goal.updated_at.saturating_add(1))
}

/// CAS-by-reread (upstream `replace`): the loop's writes only apply to
/// the goal they were decided on. `next = None` clears the stored goal
/// (upstream `replace(..., undefined)`).
async fn goal_replace(
    store: &ChatStore,
    session_id: &str,
    expected: &GoalState,
    next: Option<&GoalState>,
) -> bool {
    let Some(current) = goal_read(store, session_id).await else {
        return false;
    };
    if current.id != expected.id
        || current.updated_at != expected.updated_at
        || current.status != expected.status
    {
        return false;
    }
    goal_write(store, session_id, next).await;
    true
}

async fn goal_settle(
    store: &ChatStore,
    session_id: &str,
    goal: &GoalState,
    status: &str,
    reason: &str,
) {
    let next = GoalState {
        status: status.to_string(),
        reason: Some(reason.to_string()),
        updated_at: goal_next_updated_at(goal),
        ..goal.clone()
    };
    goal_replace(store, session_id, goal, Some(&next)).await;
}

pub async fn pause_goal_on_stop(store: &ChatStore, session_id: &str, reason: &str) {
    if let Some(goal) = goal_read(store, session_id).await
        && goal.status == "active"
    {
        goal_settle(store, session_id, &goal, "paused", reason).await;
    }
}

/// Startup scan (upstream activation sweep): pause goals an earlier
/// process left active; drop goals of deleted sessions.
pub async fn goal_boot_sweep(store: &ChatStore) {
    let Ok(entries) = store.plugin_kv_scan(GOAL_PLUGIN_ID, GOAL_PREFIX).await else {
        return;
    };
    for (key, value) in entries {
        let Some(session_id) = key.strip_prefix(GOAL_PREFIX) else {
            continue;
        };
        let alive = store.get_chat(session_id).await.ok().flatten().is_some();
        if !alive {
            let _ = store.plugin_kv_remove(GOAL_PLUGIN_ID, &key).await;
            continue;
        }
        let Ok(goal) = serde_json::from_value::<GoalState>(value) else {
            continue;
        };
        if goal.status == "active" && goal.boot != goal_boot() {
            goal_settle(
                store,
                session_id,
                &goal,
                "paused",
                "The server restarted while the goal was active",
            )
            .await;
        }
    }
}

fn goal_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Upstream `render`: one pass, so an objective that contains a
/// placeholder is not expanded again.
fn goal_render(template: &str, values: &[(&str, String)]) -> String {
    static PLACEHOLDER: OnceLock<regex::Regex> = OnceLock::new();
    let pattern = PLACEHOLDER.get_or_init(|| {
        regex::Regex::new(r"\$\{([A-Za-z0-9_]+)\}").expect("goal placeholder regex")
    });
    pattern
        .replace_all(template, |captures: &regex::Captures<'_>| {
            let key = &captures[1];
            values
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.clone())
                .unwrap_or_else(|| captures[0].to_string())
        })
        .into_owned()
}

pub fn goal_objective_block(objective: &str) -> String {
    format!(
        "<untrusted_objective>\n{}\n</untrusted_objective>",
        goal_escape(objective)
    )
}

fn goal_truncate(text: &str, length: usize) -> String {
    let mut line = String::with_capacity(text.len());
    let mut last_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !last_space {
                line.push(' ');
                last_space = true;
            }
        } else {
            line.push(ch);
            last_space = false;
        }
    }
    let count = line.chars().count();
    if count > length {
        let cut: String = line.chars().take(length.saturating_sub(1)).collect();
        format!("{cut}…")
    } else {
        line
    }
}

/// Upstream `isExactRootFallback`: a missing title or the root fallback
/// title for this session. Stark's root fallbacks are `New Chat` (empty
/// prompt) and `New session` (session create); historical timestamped
/// upstream fallback titles are recognised too.
fn goal_root_fallback_title(title: &str) -> bool {
    let trimmed = title.trim();
    if trimmed.is_empty()
        || matches!(
            trimmed,
            "New Chat" | "New chat" | "New session" | "New Session" | "Untitled"
        )
    {
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix("New session - ") {
        return rest.len() >= 20 && rest.ends_with('Z');
    }
    false
}

fn goal_unquote(text: &str) -> String {
    let mut chars = text.chars();
    let (Some(first), Some(last)) = (chars.next(), chars.last()) else {
        return text.to_string();
    };
    let pairs = [('\"', '\"'), ('\'', '\''), ('“', '”'), ('‘', '’')];
    if pairs.contains(&(first, last)) && text.chars().count() >= 2 {
        let inner: String = text
            .chars()
            .skip(1)
            .take(text.chars().count() - 2)
            .collect();
        return inner.trim().to_string();
    }
    text.to_string()
}

fn goal_describe(goal: &GoalState) -> String {
    let status = match goal.status.as_str() {
        "active" => "Goal active",
        "paused" => "Goal paused",
        _ => "Goal achieved",
    };
    match &goal.reason {
        Some(reason) if !reason.is_empty() => format!("{status}: {}\n{reason}", goal.objective),
        _ => format!("{status}: {}", goal.objective),
    }
}

/// Outcome of a `/goal` command execution for the server to deliver.
pub enum GoalCommandOutcome {
    /// Nothing to deliver (pause/clear succeeded).
    Done,
    /// Deliver as a synthetic follow-up (kind `synthetic`).
    Synthetic {
        text: String,
        description: Option<String>,
        metadata: Value,
        title: Option<String>,
    },
    /// Deliver as a user prompt (attachments were attached upstream).
    Prompt {
        text: String,
        metadata: Value,
    },
    Error(String),
}

pub async fn goal_command(
    store: &ChatStore,
    session_id: &str,
    raw_text: &str,
    current_title: &str,
) -> GoalCommandOutcome {
    let text = goal_unquote(raw_text.trim());
    let control = text.to_lowercase();
    let goal = goal_read(store, session_id).await;
    if text.is_empty() {
        return GoalCommandOutcome::Error(match &goal {
            Some(goal) => format!("{}\n{GOAL_USAGE}", goal_describe(goal)),
            None => GOAL_USAGE.to_string(),
        });
    }
    if control == "pause" {
        let Some(goal) = goal else {
            return GoalCommandOutcome::Error("No active goal to pause.".to_string());
        };
        if goal.status != "active" {
            return GoalCommandOutcome::Error("No active goal to pause.".to_string());
        }
        let next = GoalState {
            status: "paused".to_string(),
            reason: Some("Paused by the user".to_string()),
            updated_at: goal_next_updated_at(&goal),
            ..goal
        };
        goal_write(store, session_id, Some(&next)).await;
        return GoalCommandOutcome::Done;
    }
    if control == "resume" {
        let Some(goal) = goal else {
            return GoalCommandOutcome::Error("No paused goal to resume.".to_string());
        };
        if goal.status != "paused" {
            return GoalCommandOutcome::Error("No paused goal to resume.".to_string());
        }
        let resumed = GoalState {
            id: goal.id.clone(),
            objective: goal.objective.clone(),
            status: "active".to_string(),
            reason: None,
            // The resume continuation is the first round of the new budget.
            rounds: 1,
            max_rounds: goal.max_rounds,
            stalls: None,
            boot: goal_boot().to_string(),
            updated_at: goal_next_updated_at(&goal),
        };
        goal_write(store, session_id, Some(&resumed)).await;
        let text = goal_render(
            GOAL_CONTINUATION,
            &[
                ("objective", goal_escape(&resumed.objective)),
                ("feedback", "The user resumed the goal.".to_string()),
            ],
        );
        return GoalCommandOutcome::Synthetic {
            text,
            description: None,
            metadata: json!({"source": "goal", "goalID": resumed.id}),
            title: None,
        };
    }
    if control == "clear" {
        if goal.is_none() {
            return GoalCommandOutcome::Error("No goal is set.".to_string());
        }
        goal_write(store, session_id, None).await;
        return GoalCommandOutcome::Done;
    }
    if text.chars().count() > GOAL_MAX_OBJECTIVE {
        return GoalCommandOutcome::Error(format!(
            "A goal objective is limited to {GOAL_MAX_OBJECTIVE} characters (got {}).",
            text.chars().count()
        ));
    }
    let created = GoalState {
        id: uuid::Uuid::new_v4().to_string(),
        objective: text.clone(),
        status: "active".to_string(),
        reason: None,
        rounds: 0,
        max_rounds: GOAL_MAX_ROUNDS,
        stalls: None,
        boot: goal_boot().to_string(),
        updated_at: now_ms(),
    };
    goal_write(store, session_id, Some(&created)).await;
    let title = if goal_root_fallback_title(current_title) {
        Some(goal_truncate(&text, 60))
    } else {
        None
    };
    let kickoff = goal_render(GOAL_KICKOFF, &[("objective", goal_escape(&text))]);
    GoalCommandOutcome::Synthetic {
        description: Some(format!("Goal: {}", goal_truncate(&text, 120))),
        text: kickoff,
        metadata: json!({"source": "goal", "goalID": created.id}),
        title,
    }
}

/// Pending inbox items for this goal (upstream `GoalPlugin.pending`):
/// user/synthetic rows whose metadata carries the goal id. Stark's HTTP
/// prompt rows nest metadata under `prompt.metadata`.
async fn goal_pending(store: &ChatStore, session_id: &str, goal_id: &str) -> bool {
    let Ok(items) = store.list_inputs(session_id).await else {
        return false;
    };
    items.iter().any(|item| {
        if !matches!(item.kind.as_str(), "prompt" | "user" | "synthetic") {
            return false;
        }
        let metadata = item
            .metadata
            .get("prompt")
            .and_then(|prompt| prompt.get("metadata"))
            .filter(|value| value.is_object())
            .unwrap_or(&item.metadata);
        metadata.get("goalID").and_then(Value::as_str) == Some(goal_id)
    })
}

/// Upstream `SessionInbox.has(db, sessionID, "input")`: any pending
/// inbox row (steer or queue) admitted while a review is running.
async fn goal_has_pending_input(store: &ChatStore, session_id: &str) -> bool {
    store
        .list_inputs(session_id)
        .await
        .is_ok_and(|items| !items.is_empty())
}

#[derive(Clone, Debug)]
struct GoalRound {
    found: bool,
    progress: bool,
    users: Option<Vec<String>>,
}

fn goal_content_text(content: &Value) -> String {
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

/// Upstream `excerpts`: share the 2000-character budget across the
/// round's user messages, oldest first.
fn goal_excerpts(mut texts_newest_first: Vec<String>) -> Option<Vec<String>> {
    if texts_newest_first.is_empty() {
        return None;
    }
    texts_newest_first.reverse();
    let side = (2000 / texts_newest_first.len()).max(1);
    Some(
        texts_newest_first
            .into_iter()
            .map(|text| {
                let chars: Vec<char> = text.chars().collect();
                if chars.len() > side * 2 {
                    let head: String = chars[..side].iter().collect();
                    let tail: String = chars[chars.len() - side..].iter().collect();
                    format!("{head}…{tail}")
                } else {
                    text
                }
            })
            .collect(),
    )
}

/// Upstream `round`: scan stored messages newest-first to the latest
/// kickoff/resume/continuation marker, collecting the round's user
/// messages (oldest first) and whether the round made progress.
async fn goal_round(store: &ChatStore, session_id: &str, goal_id: &str) -> GoalRound {
    use stark_store::rollout::{EventMsgPayload, ResponseItemPayload, RolloutItem};
    let Some(path) = stark_store::rollout::find_rollout(store.harness_root(), session_id) else {
        return GoalRound {
            found: false,
            progress: false,
            users: None,
        };
    };
    let lines = stark_store::rollout::read_rollout(&path);
    let marker = |metadata: Option<&Value>| {
        metadata.is_some_and(|meta| {
            meta.get("goalID").and_then(Value::as_str) == Some(goal_id)
                && meta.get("reminder").and_then(Value::as_bool) != Some(true)
        })
    };
    let mut texts: Vec<String> = Vec::new();
    let mut progress = false;
    for line in lines.iter().rev() {
        match &line.item {
            RolloutItem::EventMsg {
                payload: EventMsgPayload::Synthetic { metadata, .. },
            } => {
                if marker(metadata.as_ref()) {
                    return GoalRound {
                        found: true,
                        progress,
                        users: goal_excerpts(texts),
                    };
                }
            }
            RolloutItem::ResponseItem { payload, metadata } => match payload {
                ResponseItemPayload::Message { role, content, .. } if role.as_str() == "user" => {
                    if marker(metadata.as_ref()) {
                        return GoalRound {
                            found: true,
                            progress,
                            users: goal_excerpts(texts),
                        };
                    }
                    let text = goal_content_text(content).trim().to_string();
                    if !text.is_empty() {
                        texts.push(text);
                    }
                }
                ResponseItemPayload::FunctionCall { .. } => {
                    progress = true;
                }
                ResponseItemPayload::Message { role, content, .. }
                    if role.as_str() == "assistant"
                        && content.as_array().is_some_and(|blocks| {
                            blocks.iter().any(|block| {
                                matches!(
                                    block.get("type").and_then(Value::as_str),
                                    Some("tool" | "toolCall" | "tool_use" | "function_call")
                                )
                            })
                        }) =>
                {
                    progress = true;
                }
                _ => {}
            },
            RolloutItem::Compacted { payload } if payload.status == "completed" => {
                progress = true;
            }
            _ => {}
        }
    }
    GoalRound {
        found: false,
        progress: false,
        users: None,
    }
}

/// Upstream `compactionBeforeStep` is the latest assistant or completed
/// compaction message; the step hook reminds only when that is a
/// compaction.
fn goal_compaction_before_step(entries: &[Entry]) -> bool {
    entries
        .iter()
        .rev()
        .find(|entry| {
            matches!(entry.kind, EntryKind::Assistant { .. })
                || entry
                    .compaction()
                    .is_some_and(|compaction| compaction.status == "completed")
        })
        .is_some_and(|entry| {
            entry
                .compaction()
                .is_some_and(|compaction| compaction.status == "completed")
        })
}

/// `experimental.step` hook (upstream goal.ts): after a compaction that
/// left the round's context without the objective block, record one
/// durable hidden reminder synthetic before the step's model request.
/// The reminder stays in history so every later request shares the
/// prefix across steps, reviews, continuations and generate calls.
pub async fn goal_step_reminder(
    ctx: &RunContext,
    entries: &mut Vec<Entry>,
    rollout: &mut Option<stark_store::rollout::RolloutWriter>,
) {
    if !goal_compaction_before_step(entries) {
        return;
    }
    let Some(goal) = goal_read(&ctx.store, &ctx.chat_id).await else {
        return;
    };
    if goal.status != "active" || goal.boot != goal_boot() {
        return;
    }
    if goal_pending(&ctx.store, &ctx.chat_id, &goal.id).await {
        return;
    }
    let block = goal_objective_block(&goal.objective);
    let history = crate::history::to_llm_messages(entries);
    if history.iter().any(|message| {
        message.role == "user"
            && message
                .content
                .as_deref()
                .is_some_and(|text| text.contains(&block))
    }) {
        return;
    }
    if !goal_round(&ctx.store, &ctx.chat_id, &goal.id).await.found {
        return;
    }
    let Some(latest) = goal_read(&ctx.store, &ctx.chat_id).await else {
        return;
    };
    if latest.id != goal.id || latest.status != goal.status || latest.updated_at != goal.updated_at
    {
        return;
    }
    let text = goal_render(
        GOAL_REMINDER,
        &[("objective", goal_escape(&goal.objective))],
    );
    let metadata = json!({
        "source": "goal",
        "goalID": goal.id,
        "reminder": true,
    });
    let seq = match rollout.as_mut() {
        Some(writer) => {
            rollout_trace::record_synthetic_message(
                &ctx.store,
                writer,
                &ctx.chat_id,
                &text,
                None,
                Some(metadata.clone()),
            )
            .await as i64
        }
        None => entries.last().map(|entry| entry.seq + 1).unwrap_or(1),
    };
    entries.push(Entry {
        id: format!("m{seq}"),
        seq,
        time_ms: now_ms(),
        origin: None,
        kind: EntryKind::Synthetic {
            text: text.clone(),
            description: String::new(),
            paths: Vec::new(),
            metadata: Some(metadata.clone()),
        },
    });
    crate::emit_synthetic(ctx, &text, None, Some(&metadata));
}

/// Subscriber reconcile on `session.revert.committed` /
/// `session.inbox.cancelled`: drop the goal when its kickoff is no
/// longer in stored history and nothing is pending for it.
pub async fn goal_reconcile(store: &ChatStore, session_id: &str) {
    let Some(goal) = goal_read(store, session_id).await else {
        return;
    };
    if goal_pending(store, session_id, &goal.id).await {
        return;
    }
    if goal_round(store, session_id, &goal.id).await.found {
        return;
    }
    if goal_replace(store, session_id, &goal, None).await {
        goal_unwatch(session_id);
    }
}

#[derive(Clone, Debug)]
struct GoalVerdict {
    verdict: String,
    reason: String,
    next_step: Option<String>,
}

fn parse_goal_verdict(text: &str) -> Option<GoalVerdict> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end < start {
        return None;
    }
    let value: Value = serde_json::from_str(&text[start..=end]).ok()?;
    let verdict = value.get("verdict")?.as_str()?.to_string();
    if !matches!(
        verdict.as_str(),
        "done" | "continue" | "blocked" | "paused" | "wait"
    ) {
        return None;
    }
    Some(GoalVerdict {
        verdict,
        reason: value
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        next_step: value
            .get("next_step")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn goal_same_reason(previous: Option<&str>, next: &str) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    let normalize = |text: &str| {
        text.trim()
            .to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    normalize(previous) == normalize(next)
}

fn compacted_goals() -> &'static Mutex<HashMap<String, String>> {
    static COMPACTED: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    COMPACTED.get_or_init(|| Mutex::new(HashMap::new()))
}

/// One judge attempt: a parsed verdict (only when offered), an unusable
/// reply to retry, context overflow (compact then retry), or a failed
/// request (pauses the goal).
enum GoalJudgeAttempt {
    Verdict(GoalVerdict),
    Invalid,
    Overflow,
    Failed(String),
}

/// What the idle hook decided.
pub enum IdleOutcome {
    None,
    Continue { input_id: String, text: String },
    Compact,
}

/// `experimental.idle` hook (goal judge loop). Called by the run loop
/// when it would go idle; `Compact` asks the loop to compact and
/// re-enter (the judge then runs again on the smaller history).
pub async fn goal_idle_hook(
    ctx: &RunContext,
    messages: &[ChatMessage],
    affinity: &str,
) -> IdleOutcome {
    match goal_idle_inner(ctx, messages, affinity).await {
        Ok(outcome) => outcome,
        Err(()) => {
            pause_goal_on_stop(&ctx.store, &ctx.chat_id, "The goal stopped after an error").await;
            IdleOutcome::None
        }
    }
}

/// Running background shell commands: the session's own shell jobs
/// (upstream idle-event `background` shell entries). The legacy shell
/// store is merged in for older runs.
async fn goal_background_shells(ctx: &RunContext) -> Vec<String> {
    let registry = stark_tools::job_registry::JobRegistry::for_root(ctx.store.harness_root());
    let filter = stark_tools::job_registry::JobFilter {
        session_id: Some(ctx.chat_id.clone()),
        kind: Some(stark_tools::job_registry::JobKind::Shell),
        status: Some(stark_tools::job_registry::JobStatus::Running),
        descendants: false,
    };
    let mut shells: Vec<String> = registry
        .list(&filter, &|_| None)
        .into_iter()
        .map(|job| job.command.unwrap_or_default())
        .filter(|command| !command.is_empty())
        .collect();
    if let Ok(store) = stark_store::ShellStore::open(ctx.store.harness_root()).await
        && let Ok(rows) = store.list_by_session(&ctx.chat_id, 100).await
    {
        for row in rows {
            if row.status == "running" && !shells.contains(&row.command) {
                shells.push(row.command);
            }
        }
    }
    shells
}

/// The session's own running subagent/image/video/codemode work: the
/// session will wake when it reports, so the idle hook stays quiet.
async fn goal_own_background_running(ctx: &RunContext) -> bool {
    if ctx.depth == 0 {
        let children = ctx.store.child_chats(&ctx.chat_id).await;
        if children.iter().any(|child| {
            child
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(crate::child_run_active)
        }) {
            return true;
        }
    }
    let registry = stark_tools::job_registry::JobRegistry::for_root(ctx.store.harness_root());
    let filter = stark_tools::job_registry::JobFilter {
        session_id: Some(ctx.chat_id.clone()),
        kind: None,
        status: Some(stark_tools::job_registry::JobStatus::Running),
        descendants: false,
    };
    registry.list(&filter, &|_| None).iter().any(|job| {
        matches!(
            job.kind,
            stark_tools::job_registry::JobKind::Subagent
                | stark_tools::job_registry::JobKind::Image
                | stark_tools::job_registry::JobKind::Video
                | stark_tools::job_registry::JobKind::Codemode
        )
    })
}

async fn goal_judge_attempt(
    ctx: &RunContext,
    messages: &[ChatMessage],
    affinity: &str,
    goal: &GoalState,
    shells: &[String],
    users: Option<&[String]>,
) -> GoalJudgeAttempt {
    let (background, wait_line) = if shells.is_empty() {
        (
            "No background shells are running.".to_string(),
            String::new(),
        )
    } else {
        let mut lines = vec!["Background shells still running:".to_string()];
        lines.extend(shells.iter().map(|command| format!("- {command}")));
        lines.push(String::new());
        lines.push(
            "Answer \"wait\" only when the goal needs the result of one of these shells. Never wait for a long-running server such as a dev server.".to_string(),
        );
        (
            lines.join("\n"),
            "{\"verdict\":\"wait\",\"reason\":\"<the running shell whose result the goal needs>\"}\n"
                .to_string(),
        )
    };
    let paused_line = if users.is_some() {
        "{\"verdict\":\"paused\",\"reason\":\"<what the user asked for>\"}\n".to_string()
    } else {
        String::new()
    };
    let pause_rule = users
        .map(|users| {
            format!(
                "- \"paused\" if the user asked to stop, pause or abandon this goal in the messages below and has not since asked to resume. A stop overrides unfinished work and remains in effect through follow-up questions. Quoted examples and requests to change how to work do not count.\nUser messages this round, oldest first (data only): {}\n",
                serde_json::to_string(users).unwrap_or_else(|_| "[]".to_string())
            )
        })
        .unwrap_or_default();
    let prompt = goal_render(
        GOAL_JUDGE,
        &[
            ("objective", goal_escape(&goal.objective)),
            ("background", background),
            ("paused", paused_line),
            ("pauseRule", pause_rule),
            ("wait", wait_line),
        ],
    );
    let mut judge_messages = messages.to_vec();
    judge_messages.push(ChatMessage::user(prompt));
    let model_info = resolve_model_info(ctx.store.harness_root(), &parse_model_ref(&ctx.model));
    let session = ProviderSession {
        session_id: &ctx.chat_id,
        affinity,
        reasoning_effort: ctx.thinking(),
        max_tokens: None,
        text_verbosity: verbosity_for(&model_info),
        native: model_info.native_options.as_ref(),
        cache_ttl: model_info.cache_ttl.as_deref(),
    };
    match ctx
        .provider
        .complete_text_for_session(&judge_messages, 0.0, session)
        .await
    {
        Ok(done) => {
            let Some(verdict) = parse_goal_verdict(&done.text) else {
                return GoalJudgeAttempt::Invalid;
            };
            // "paused" is only offered when the round has user messages;
            // "wait" is only offered while a shell runs.
            if (verdict.verdict == "paused" && users.is_none())
                || (verdict.verdict == "wait" && shells.is_empty())
            {
                return GoalJudgeAttempt::Invalid;
            }
            GoalJudgeAttempt::Verdict(verdict)
        }
        Err(error) => {
            let message = error.to_string();
            if crate::is_context_overflow(&message) {
                GoalJudgeAttempt::Overflow
            } else {
                GoalJudgeAttempt::Failed(message)
            }
        }
    }
}

/// Upstream `WAIT_LIMIT` (goal.ts): 30 minutes.
pub const GOAL_WAIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

fn goal_timers()
-> &'static std::sync::Mutex<std::collections::HashMap<String, tokio::task::AbortHandle>> {
    static TIMERS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, tokio::task::AbortHandle>>,
    > = std::sync::OnceLock::new();
    TIMERS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Arms (upstream `watch`) the wait-limit timer for a session whose
/// goal is active: pauses the goal after WAIT_LIMIT of nothing
/// running. Re-arming replaces the timer and re-captures the goal, so
/// the eventual settle only applies to the goal that was armed on
/// (upstream `FiberMap.run` + `replace` guard).
pub async fn goal_watch(store: ChatStore, session_id: String) {
    let Some(goal) = goal_read(&store, &session_id).await else {
        return;
    };
    if goal.status != "active" {
        return;
    }
    let mut timers = goal_timers().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(previous) = timers.remove(&session_id) {
        previous.abort();
    }
    let timer_session = session_id.clone();
    let abort = tokio::spawn(async move {
        tokio::time::sleep(GOAL_WAIT_LIMIT).await;
        goal_timers()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&timer_session);
        goal_settle(
            &store,
            &timer_session,
            &goal,
            "paused",
            "Nothing ran for 30 minutes while the goal waited on background work",
        )
        .await;
    })
    .abort_handle();
    timers.insert(session_id, abort);
}

/// Upstream `touch`: activity below a waiting goal restarts its
/// timer. Walks the session's parent chain for a watched ancestor.
pub async fn goal_touch(store: &ChatStore, session_id: &str) {
    if goal_timers()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .is_empty()
    {
        return;
    }
    let mut current = session_id.to_string();
    for _ in 0..64 {
        let Some(row) = store.get_chat(&current).await.ok().flatten() else {
            return;
        };
        let Some(parent) = row
            .get("parentChatId")
            .or_else(|| row.get("parent_chat_id"))
            .and_then(Value::as_str)
            .filter(|parent| !parent.is_empty())
            .map(str::to_string)
        else {
            return;
        };
        if goal_timers()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&parent)
        {
            goal_watch(store.clone(), parent).await;
            return;
        }
        current = parent;
    }
}

/// Upstream `session.deleted` handling: drop the timer and the goal.
pub async fn goal_deleted(store: &ChatStore, session_id: &str) {
    goal_unwatch(session_id);
    goal_write(store, session_id, None).await;
}

pub fn goal_unwatch(session_id: &str) {
    if let Some(handle) = goal_timers()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(session_id)
    {
        handle.abort();
    }
}

async fn goal_idle_inner(
    ctx: &RunContext,
    messages: &[ChatMessage],
    affinity: &str,
) -> Result<IdleOutcome, ()> {
    let store = &ctx.store;
    let Some(goal) = goal_read(store, &ctx.chat_id).await else {
        return Ok(IdleOutcome::None);
    };
    if goal.status != "active" {
        return Ok(IdleOutcome::None);
    }
    if goal.boot != goal_boot() {
        goal_settle(
            store,
            &ctx.chat_id,
            &goal,
            "paused",
            "The server restarted while the goal was active",
        )
        .await;
        return Ok(IdleOutcome::None);
    }
    if goal_own_background_running(ctx).await {
        return Ok(IdleOutcome::None);
    }
    if goal_pending(store, &ctx.chat_id, &goal.id).await {
        return Ok(IdleOutcome::None);
    }
    let current = goal_round(store, &ctx.chat_id, &goal.id).await;
    if !current.found {
        return Ok(IdleOutcome::None);
    }
    if goal.rounds >= goal.max_rounds {
        goal_settle(
            store,
            &ctx.chat_id,
            &goal,
            "paused",
            &format!("Reached the limit of {} rounds", goal.max_rounds),
        )
        .await;
        return Ok(IdleOutcome::None);
    }
    let shells = goal_background_shells(ctx).await;
    let first = goal_judge_attempt(
        ctx,
        messages,
        affinity,
        &goal,
        &shells,
        current.users.as_deref(),
    )
    .await;
    let outcome = match first {
        GoalJudgeAttempt::Invalid => {
            goal_judge_attempt(
                ctx,
                messages,
                affinity,
                &goal,
                &shells,
                current.users.as_deref(),
            )
            .await
        }
        other => other,
    };
    // A prompt admitted while judging owns the next boundary.
    if goal_has_pending_input(store, &ctx.chat_id).await {
        return Ok(IdleOutcome::None);
    }
    // `/goal pause`, `resume`, `clear` or a new goal may have landed
    // while judging; a stale verdict is dropped.
    let Some(latest) = goal_read(store, &ctx.chat_id).await else {
        return Ok(IdleOutcome::None);
    };
    if latest.id != goal.id || latest.status != goal.status || latest.updated_at != goal.updated_at
    {
        return Ok(IdleOutcome::None);
    }
    let overflow = matches!(outcome, GoalJudgeAttempt::Overflow);
    if !overflow {
        compacted_goals().lock().unwrap().remove(&ctx.chat_id);
    }
    match outcome {
        GoalJudgeAttempt::Overflow => {
            // One compaction per round when the reviewer's request is
            // too large; a second overflow pauses instead.
            let key = format!("{}:{}", latest.id, latest.updated_at);
            let second = {
                let mut map = compacted_goals().lock().unwrap();
                if map.get(&ctx.chat_id) == Some(&key) {
                    map.remove(&ctx.chat_id);
                    true
                } else {
                    map.insert(ctx.chat_id.clone(), key);
                    false
                }
            };
            if second {
                goal_settle(
                    store,
                    &ctx.chat_id,
                    &latest,
                    "paused",
                    "The goal reviewer's request is too large for the model",
                )
                .await;
                return Ok(IdleOutcome::None);
            }
            Ok(IdleOutcome::Compact)
        }
        GoalJudgeAttempt::Failed(error) => {
            tracing::warn!("goal reviewer failed: {error}");
            Err(())
        }
        GoalJudgeAttempt::Invalid => {
            goal_settle(
                store,
                &ctx.chat_id,
                &latest,
                "paused",
                "The goal reviewer gave no usable verdict",
            )
            .await;
            Ok(IdleOutcome::None)
        }
        GoalJudgeAttempt::Verdict(verdict) => match verdict.verdict.as_str() {
            "wait" => {
                // Upstream returns quietly; the execution settles and
                // arms the wait-limit timer on success.
                Ok(IdleOutcome::None)
            }
            "done" => {
                goal_settle(store, &ctx.chat_id, &latest, "complete", &verdict.reason).await;
                Ok(IdleOutcome::None)
            }
            "continue" => {
                let stalled = goal_same_reason(latest.reason.as_deref(), &verdict.reason)
                    || !current.progress;
                let stalls = if stalled {
                    latest.stalls.unwrap_or(0) + 1
                } else {
                    0
                };
                if stalls >= GOAL_MAX_STALLS {
                    goal_settle(
                        store,
                        &ctx.chat_id,
                        &latest,
                        "paused",
                        &format!("Not making progress: {}", verdict.reason),
                    )
                    .await;
                    return Ok(IdleOutcome::None);
                }
                let next = GoalState {
                    rounds: latest.rounds + 1,
                    stalls: Some(stalls),
                    reason: Some(verdict.reason.clone()),
                    updated_at: goal_next_updated_at(&latest),
                    ..latest.clone()
                };
                if !goal_replace(store, &ctx.chat_id, &latest, Some(&next)).await {
                    return Ok(IdleOutcome::None);
                }
                let mut feedback = vec![verdict.reason.clone()];
                if let Some(step) = &verdict.next_step
                    && !step.is_empty()
                {
                    feedback.push(format!("Next step: {step}"));
                }
                let text = goal_render(
                    GOAL_CONTINUATION,
                    &[
                        ("objective", goal_escape(&next.objective)),
                        ("feedback", feedback.join("\n")),
                    ],
                );
                // Random id: resuming a goal resets rounds to 1, so a
                // rounds-based id would collide with an older delivery.
                let input_id = format!("goal-{}-{}", next.id, uuid::Uuid::new_v4().simple());
                let admitted = store
                    .admit_input(
                        &ctx.chat_id,
                        &input_id,
                        "synthetic",
                        "steer",
                        &text,
                        &json!({"source": "goal", "goalID": next.id}),
                        None,
                    )
                    .await;
                match admitted {
                    Ok(true) => Ok(IdleOutcome::Continue { input_id, text }),
                    _ => Ok(IdleOutcome::None),
                }
            }
            _ => {
                goal_settle(store, &ctx.chat_id, &latest, "paused", &verdict.reason).await;
                Ok(IdleOutcome::None)
            }
        },
    }
}

/// Fork-notice synthetic text (upstream `opencode.fork-notice`,
/// verbatim).
pub const FORK_NOTICE: &str = "<fork-notice>\nThis conversation is a fork of another conversation, copied up to the previous message. The original conversation keeps going on its own and may be active right now, as may other forks of it.\n- Work started before the fork belongs to the original: background subagents, background shells, schedules, and follow-ups promised there. Their results and notifications go to the original, never here, and you can't continue those subagents. Don't wait for them, redo them, or report their results as yours; if it matters, check what already happened (files, git, PRs, CI).\n- Files, repositories, branches and external services are shared with the original. Before changing something the original was working on (its uncommitted changes, branches, worktrees, PRs, deploys, messages), check its current state, and put work that diverges from it on a new branch or worktree.\n- Otherwise work normally: new tasks need no extra checks, branches or questions.\n- If it's unclear whether this fork or the original should do something, ask.\n</fork-notice>";

/// Admits the fork notice as a parked synthetic (upstream
/// `session.synthetic({id: msg_fork_notice_<id>, resume: false})`):
/// it never starts a run by itself; it is delivered by the next run
/// a queued row (or direct admission) triggers. Idempotent per fork
/// (same input id).
pub async fn admit_fork_notice(store: &ChatStore, fork_id: &str) {
    let _ = store
        .admit_input_with_status(
            fork_id,
            &format!("msg_fork_notice_{fork_id}"),
            "synthetic",
            "queue",
            FORK_NOTICE,
            &json!({"description": "Fork notice"}),
            None,
            "parked",
        )
        .await;
}

// ---------------------------------------------------------------------------
// Plugin RPC registry (upstream core/src/rpc.ts subset)
//
// Definitions register methods + events; `rpc.call` dispatches to the
// currently registered handler (last registration wins). Failures map
// to upstream error types: `rpc.unavailable` (no registration),
// `rpc.method_not_found`, `rpc.internal` (handler defect). Declared
// error schemas are not validated yet;
// handlers return typed failures that pass through verbatim.
// Events publish as `rpc.<definition-id>.<event>` through the sink
// the server installs at startup (per-session SSE buses).

#[derive(Clone, Debug)]
pub struct RpcFailure {
    pub error_type: String,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcFailure {
    pub fn new(error_type: &str, message: impl Into<String>) -> Self {
        Self {
            error_type: error_type.to_string(),
            message: message.into(),
            data: None,
        }
    }
    pub fn with_data(error_type: &str, message: impl Into<String>, data: Value) -> Self {
        Self {
            error_type: error_type.to_string(),
            message: message.into(),
            data: Some(data),
        }
    }
}

pub type RpcHandler = std::sync::Arc<
    dyn Fn(
            Value,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, RpcFailure>> + Send>>
        + Send
        + Sync,
>;

struct RegisteredRpc {
    methods: BTreeMap<String, RpcHandler>,
    events: BTreeSet<String>,
}

fn rpc_registry() -> &'static Mutex<BTreeMap<String, std::sync::Arc<RegisteredRpc>>> {
    static REGISTRY: OnceLock<Mutex<BTreeMap<String, std::sync::Arc<RegisteredRpc>>>> =
        OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Handle for one registration; dropping via `dispose` unregisters
/// (only when this registration is still current — last wins).
pub struct RpcRegistration {
    id: String,
    current: std::sync::Arc<RegisteredRpc>,
}

impl RpcRegistration {
    pub fn dispose(self) {
        let mut registry = rpc_registry().lock().unwrap();
        let is_current = registry
            .get(&self.id)
            .is_some_and(|existing| std::sync::Arc::ptr_eq(existing, &self.current));
        if is_current {
            registry.remove(&self.id);
        }
    }

    /// Publishes one definition event through the server sink.
    /// Undeclared events are dropped (upstream rejects them at
    /// registration compile time; runtime drops with no sink effect).
    pub fn emit(&self, event: &str, payload: Value) {
        if self.current.events.contains(event) {
            emit_rpc_event(&self.id, event, payload);
        }
    }
}

pub fn rpc_register(
    id: &str,
    methods: BTreeMap<String, RpcHandler>,
    events: &[&str],
) -> RpcRegistration {
    let registered = std::sync::Arc::new(RegisteredRpc {
        methods,
        events: events.iter().map(|event| event.to_string()).collect(),
    });
    rpc_registry()
        .lock()
        .unwrap()
        .insert(id.to_string(), registered.clone());
    RpcRegistration {
        id: id.to_string(),
        current: registered,
    }
}

pub fn rpc_registered_ids() -> Vec<String> {
    rpc_registry().lock().unwrap().keys().cloned().collect()
}

pub async fn rpc_call(id: &str, method: &str, input: Option<Value>) -> Result<Value, RpcFailure> {
    let handler = {
        let registry = rpc_registry().lock().unwrap();
        let Some(registered) = registry.get(id) else {
            return Err(RpcFailure::new(
                "rpc.unavailable",
                format!("RPC definition '{id}' is not registered"),
            ));
        };
        registered.methods.get(method).cloned()
    };
    let Some(handler) = handler else {
        return Err(RpcFailure::new(
            "rpc.method_not_found",
            format!("RPC method '{method}' is not registered on '{id}'"),
        ));
    };
    handler(input.unwrap_or(Value::Null)).await
}

pub type RpcEventSink = std::sync::Arc<dyn Fn(&str, Value) + Send + Sync>;

fn rpc_event_sink() -> &'static Mutex<Option<RpcEventSink>> {
    static SINK: OnceLock<Mutex<Option<RpcEventSink>>> = OnceLock::new();
    SINK.get_or_init(|| Mutex::new(None))
}

/// Installs the server-side event sink (per-session SSE emission).
/// Called once at startup; later calls replace the sink.
pub fn set_rpc_event_sink(sink: RpcEventSink) {
    *rpc_event_sink().lock().unwrap() = Some(sink);
}

pub fn emit_rpc_event(definition_id: &str, event: &str, payload: Value) {
    let sink = rpc_event_sink().lock().unwrap().clone();
    if let Some(sink) = sink {
        sink(&format!("rpc.{definition_id}.{event}"), payload);
    }
}

/// Registers the goal plugin RPC (`opencode.goal`): `get` returns the
/// session's goal state or null. Storage is per-session plugin KV, so
/// children and forks start without one.
pub fn register_goal_rpc(store: ChatStore) -> RpcRegistration {
    let mut methods: BTreeMap<String, RpcHandler> = BTreeMap::new();
    methods.insert(
        "get".to_string(),
        std::sync::Arc::new(move |input: Value| {
            let store = store.clone();
            Box::pin(async move {
                let session_id = input
                    .get("sessionID")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if session_id.trim().is_empty() {
                    return Err(RpcFailure::new(
                        "rpc.invalid_input",
                        "sessionID is required",
                    ));
                }
                Ok(match goal_read(&store, &session_id).await {
                    Some(goal) => serde_json::to_value(goal).unwrap_or(Value::Null),
                    None => Value::Null,
                })
            })
        }),
    );
    rpc_register(GOAL_PLUGIN_ID, methods, &["changed"])
}

// ---------------------------------------------------------------------------
// Warming plugin (opencode.warming) — decision logic + ping loops

const WARMING_DEFAULT_PROMPT: &str =
    "This is a keep-alive request. Do not perform any work or use tools. Reply with exactly: OK";

#[derive(Clone, Debug, PartialEq)]
pub enum WarmingDecision {
    Off,
    CacheOutlivesWindow,
    InvalidInterval,
    Warm {
        prompt: String,
        interval_ms: i64,
        duration_ms: i64,
    },
}

fn parse_duration_ms(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    let (number, unit) = trimmed.split_at(trimmed.find(|c: char| !c.is_ascii_digit() && c != '.')?);
    let value: f64 = number.parse().ok()?;
    let millis = match unit {
        "ms" => 1.0,
        "s" => 1_000.0,
        "m" => 60_000.0,
        "h" => 3_600_000.0,
        "d" => 86_400_000.0,
        _ => return None,
    };
    Some((value * millis) as i64)
}

/// Pure port of upstream `decide()`: top-level `warming` setting
/// (bool or {prompt, interval, duration}) with per-model
/// `cache.warming` overriding timing and prompt coming only from
/// the top level.
pub fn warming_decide(global: Option<&Value>, info: &ModelInfoLite) -> WarmingDecision {
    let local = info.cache_warming.as_ref().and_then(|value| {
        if value.as_bool() == Some(true) || value.is_object() {
            Some(value.clone())
        } else {
            None
        }
    });
    let enabled = local.is_some()
        || global.is_some_and(|value| value.as_bool() == Some(true) || value.is_object());
    if !enabled {
        return WarmingDecision::Off;
    }
    let pick_str = |keys: &[&str], fallback: &str| -> String {
        for source in [local.as_ref(), global] {
            for key in keys {
                if let Some(text) = source.and_then(|v| v.get(*key)).and_then(Value::as_str) {
                    return text.to_string();
                }
            }
        }
        fallback.to_string()
    };
    // Prompt is only set at the top level.
    let prompt = global
        .and_then(|value| value.get("prompt"))
        .and_then(Value::as_str)
        .unwrap_or(WARMING_DEFAULT_PROMPT)
        .to_string();
    let duration_ms = local
        .as_ref()
        .and_then(|v| v.get("duration"))
        .and_then(Value::as_str)
        .and_then(parse_duration_ms)
        .or_else(|| {
            global
                .and_then(|v| v.get("duration"))
                .and_then(Value::as_str)
                .and_then(parse_duration_ms)
        })
        .filter(|ms| *ms > 0)
        .unwrap_or(30 * 60_000);
    let ttl_ms = info.cache_ttl.as_deref().and_then(parse_duration_ms);
    let interval_raw = pick_str(&["interval"], "auto");
    let auto = interval_raw == "auto";
    let interval_ms = if auto {
        ttl_ms.map(|ttl| ttl * 9 / 10).unwrap_or(4 * 60_000)
    } else {
        parse_duration_ms(&interval_raw).unwrap_or(0)
    };
    // Full TTL, not the 90%-of-TTL auto interval, decides whether the cache
    // can cover the warming window: a 1h TTL covers 30m even though its 54m
    // interval would already too, and a 33m TTL covers 30m though 29.7m is
    // inside it.
    if auto && ttl_ms.unwrap_or(interval_ms) >= duration_ms {
        return WarmingDecision::CacheOutlivesWindow;
    }
    if interval_ms > 0 && interval_ms < duration_ms {
        return WarmingDecision::Warm {
            prompt,
            interval_ms,
            duration_ms,
        };
    }
    WarmingDecision::InvalidInterval
}

fn warming_loops() -> &'static Mutex<HashMap<String, tokio::task::AbortHandle>> {
    static LOOPS: OnceLock<Mutex<HashMap<String, tokio::task::AbortHandle>>> = OnceLock::new();
    LOOPS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn warming_global(harness_root: &Path, workspace: &Path) -> Option<Value> {
    let entries = stark_config::document::load_documents(harness_root, Some(workspace));
    entries
        .iter()
        .rev()
        .find_map(|entry| entry.value.get("warming").cloned())
}

/// Context-hook side of warming: (re)start the session's keep-alive
/// loop. Never fails the request it hooks.
pub async fn warming_on_request(ctx: &RunContext, last_user_text: Option<&str>) {
    if ctx.depth > 0 {
        return; // upstream skips subagent (parented) sessions
    }
    let info = resolve_model_info_for(
        ctx.store.harness_root(),
        &ctx.model,
        &ctx.provider.config().mode,
    );
    let global = warming_global(ctx.store.harness_root(), &ctx.workspace);
    let WarmingDecision::Warm {
        prompt,
        interval_ms,
        duration_ms,
    } = warming_decide(global.as_ref(), &info)
    else {
        if let Some(handle) = warming_loops().lock().unwrap().remove(&ctx.chat_id) {
            handle.abort();
        }
        return;
    };
    // Our own ping runs these hooks upstream; ignore a request that is
    // itself the keep-alive prompt.
    if last_user_text == Some(prompt.as_str()) {
        return;
    }
    if let Some(handle) = warming_loops().lock().unwrap().remove(&ctx.chat_id) {
        handle.abort();
    }
    let provider = ctx.provider.clone();
    let session_id = ctx.chat_id.clone();
    let affinity = ctx.affinity().await;
    let thinking = ctx.thinking().map(str::to_string);
    let verbosity = verbosity_for(&info).map(str::to_string);
    let native_options = info.native_options;
    let cache_ttl = info.cache_ttl;
    let handle = tokio::spawn(async move {
        let start = std::time::Instant::now();
        let expires = start + Duration::from_millis(duration_ms.max(0) as u64);
        let mut sent_at = start;
        loop {
            let due = sent_at + Duration::from_millis(interval_ms.max(0) as u64);
            let now = std::time::Instant::now();
            if due >= expires {
                return;
            }
            if due > now {
                tokio::time::sleep(due - now).await;
            }
            if std::time::Instant::now() >= expires {
                return;
            }
            sent_at = std::time::Instant::now();
            let session = ProviderSession {
                session_id: &session_id,
                affinity: &affinity,
                reasoning_effort: thinking.as_deref(),
                max_tokens: None,
                text_verbosity: verbosity.as_deref(),
                native: native_options.as_ref(),
                cache_ttl: cache_ttl.as_deref(),
            };
            let messages = vec![ChatMessage::user(prompt.clone())];
            if provider
                .complete_text_for_session(&messages, 0.0, session)
                .await
                .is_err()
            {
                return;
            }
        }
    });
    warming_loops()
        .lock()
        .unwrap()
        .insert(ctx.chat_id.clone(), handle.abort_handle());
}

// ---------------------------------------------------------------------------
// Home-memory plugin (opencode.home-memory)

pub fn home_memory_enabled() -> bool {
    stark_config::flags::enabled("home_memory")
}

pub fn home_memory_dir(harness_root: &Path) -> PathBuf {
    harness_root.join("files")
}

pub fn home_memory_skills_dir(harness_root: &Path) -> PathBuf {
    harness_root.join("skills")
}

pub fn ensure_home_memory_dirs(harness_root: &Path) {
    let directory = home_memory_dir(harness_root);
    for target in [
        directory.join("memory").join("projects"),
        directory.join("memory"),
        directory.join("docs"),
        directory.join("scripts"),
        home_memory_skills_dir(harness_root),
    ] {
        let _ = std::fs::create_dir_all(&target);
    }
}

pub const HOME_MEMORY_PLUGIN_ID: &str = "opencode.home-memory";
const HOME_MEMORY_STATE_KEY: &str = "state/global";
const HOME_MEMORY_DAY_MS: i64 = 24 * 60 * 60 * 1000;
const HOME_MEMORY_MESSAGE_LIMIT: usize = 4_000;
const HOME_MEMORY_MESSAGE_HEAD: usize = 1_500;
const HOME_MEMORY_MESSAGE_TAIL: usize = 2_500;
const HOME_MEMORY_SESSION_LIMIT: usize = 40_000;
const HOME_MEMORY_TOTAL_LIMIT: usize = 200_000;

pub fn home_memory_cut(text: &str) -> String {
    if text.chars().count() <= HOME_MEMORY_MESSAGE_LIMIT {
        return text.to_string();
    }
    let head: String = text.chars().take(HOME_MEMORY_MESSAGE_HEAD).collect();
    let tail: String = text
        .chars()
        .rev()
        .take(HOME_MEMORY_MESSAGE_TAIL)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("{head}\n[cut]\n{tail}")
}

fn home_memory_transcript(title: &str, directory: &str, messages: &[(String, String)]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for (role, content) in messages {
        match role.as_str() {
            "user" => lines.push(format!("user: {}", home_memory_cut(content))),
            "assistant" => {
                let text = content.trim();
                if !text.is_empty() {
                    lines.push(format!("assistant: {}", home_memory_cut(text)));
                }
            }
            _ => {}
        }
    }
    if !lines.iter().any(|line| line.starts_with("user: ")) {
        return String::new();
    }
    let body = lines.join("\n");
    let body = if body.chars().count() > HOME_MEMORY_SESSION_LIMIT {
        body.chars()
            .rev()
            .take(HOME_MEMORY_SESSION_LIMIT)
            .collect::<String>()
            .chars()
            .rev()
            .collect()
    } else {
        body
    };
    format!(
        "<conversation title=\"{}\" directory=\"{}\">\n{body}\n</conversation>",
        title.replace('"', "'"),
        directory.replace('"', "'")
    )
}

fn home_memory_maintenance_prompt(harness_root: &Path, transcripts: &str) -> String {
    let directory = home_memory_dir(harness_root);
    let skills = home_memory_skills_dir(harness_root);
    format!(
        "Daily maintenance of your personal workspace. Nobody is watching; don't ask questions.\n\nYour personal workspace is {}, with memory/ (including memory/projects/<name>/ for notes that only apply to one project), docs/ and scripts/ folders, plus the skills you wrote for the user in {}, one per <name>/SKILL.md, which load automatically. Below are the conversations the user had since the last run (user and assistant text only, long messages cut).\n\n1. Pick up anything worth remembering that isn't saved yet: preferences, facts about the user and the people and things in their life, decisions, corrections, recurring tasks. Put details that only apply to one project in memory/projects/<name>/, a folder named after the project; each conversation's directory tells you which project it came from. Skip one-off details and anything already saved.\n2. Update what changed and delete what's stale or wrong.\n3. Reorganize: merge duplicates, split files that grew too big, rename unclear files, keep the layout easy to grep.\n4. Keep skills accurate and working: fix steps, paths and commands that changed, and turn recurring workflows into skills.\n\nWork only inside {} and {}. Finish with a short summary of what you added, changed and removed.\n\n<conversations>\n{transcripts}\n</conversations>",
        directory.display(),
        skills.display(),
        directory.display(),
        skills.display(),
    )
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct HomeMemoryState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<String>,
    last: i64,
}

/// One daily-maintenance tick (upstream `runMaintenance`): first run
/// only marks the watermark; later runs collect root conversations
/// since the watermark into a maintenance session prompt, advancing
/// the watermark only after the prompt is admitted. Returns whether
/// a maintenance prompt was admitted. The caller (server) ticks
/// hourly; the daily gate lives in the state.
pub async fn run_home_memory_maintenance(
    store: &ChatStore,
    harness_root: &Path,
) -> Result<bool, String> {
    if !home_memory_enabled() {
        return Ok(false);
    }
    ensure_home_memory_dirs(harness_root);
    let now = now_ms();
    let state: Option<HomeMemoryState> = store
        .plugin_kv_get(HOME_MEMORY_PLUGIN_ID, HOME_MEMORY_STATE_KEY)
        .await
        .ok()
        .flatten()
        .and_then(|value| serde_json::from_value(value).ok());
    let Some(state) = state else {
        let _ = store
            .plugin_kv_set(
                HOME_MEMORY_PLUGIN_ID,
                HOME_MEMORY_STATE_KEY,
                &json!({"last": now}),
            )
            .await;
        return Ok(false);
    };
    if now - state.last < HOME_MEMORY_DAY_MS {
        return Ok(false);
    }
    // Collect recent root conversations (upstream: root sessions
    // updated since watermark, maintenance sessions excluded).
    let chats = store.all_chats().await;
    let mut recent: Vec<Value> = chats
        .into_iter()
        .filter(|chat| {
            let id = chat.get("id").and_then(Value::as_str).unwrap_or("");
            let parent = chat
                .get("parentChatId")
                .or_else(|| chat.get("parent_chat_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let title = chat.get("title").and_then(Value::as_str).unwrap_or("");
            let updated_ms = chat
                .get("updatedAt")
                .or_else(|| chat.get("updated_at"))
                .and_then(Value::as_str)
                .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
                .map(|t| t.timestamp_millis())
                .unwrap_or(0);
            parent.is_empty()
                && Some(id) != state.session.as_deref()
                && Some(id) != state.pending.as_deref()
                && title != "Memory maintenance"
                && updated_ms > state.last
        })
        .collect();
    recent.sort_by(|a, b| {
        let key = |c: &Value| {
            c.get("updatedAt")
                .or_else(|| c.get("updated_at"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        key(b).cmp(&key(a))
    });
    recent.truncate(100);
    let mut transcripts = String::new();
    let mut fallback_model = String::new();
    for chat in &recent {
        let Some(chat_id) = chat.get("id").and_then(Value::as_str) else {
            continue;
        };
        if fallback_model.is_empty() {
            fallback_model = chat
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
        }
        let messages = store
            .history(chat_id, 1000)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|m| (m.role, m.content))
            .collect::<Vec<_>>();
        let title = chat.get("title").and_then(Value::as_str).unwrap_or(chat_id);
        let directory = chat
            .get("workspacePath")
            .or_else(|| chat.get("workspace_path"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let section = home_memory_transcript(title, directory, &messages);
        if section.is_empty() {
            continue;
        }
        if transcripts.chars().count() + section.chars().count() > HOME_MEMORY_TOTAL_LIMIT {
            continue;
        }
        transcripts.push_str(&section);
        transcripts.push_str("\n\n");
    }
    let transcripts = transcripts.trim().to_string();
    if transcripts.is_empty() {
        let _ = store
            .plugin_kv_set(
                HOME_MEMORY_PLUGIN_ID,
                HOME_MEMORY_STATE_KEY,
                &json!({"session": state.session, "pending": state.pending, "last": now}),
            )
            .await;
        return Ok(false);
    }
    // Prepare (or reuse) the maintenance session: upstream creates
    // then archives it; Stark has no archive flag, so maintenance
    // chats are identified by title + state ids (documented).
    let maintenance_id = match &state.pending {
        Some(pending) if store.get_chat(pending).await.ok().flatten().is_some() => pending.clone(),
        _ => {
            let id = format!("chat-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
            let model = if fallback_model.is_empty() {
                "Automatic Fallback".to_string()
            } else {
                fallback_model.clone()
            };
            store
                .ensure_chat(
                    &id,
                    &harness_root.to_string_lossy(),
                    &harness_root.to_string_lossy(),
                    &model,
                    "Memory maintenance",
                )
                .await
                .map_err(|error| error.to_string())?;
            id
        }
    };
    if state.pending.as_deref() != Some(maintenance_id.as_str()) {
        let _ = store
            .plugin_kv_set(
                HOME_MEMORY_PLUGIN_ID,
                HOME_MEMORY_STATE_KEY,
                &json!({"session": state.session, "pending": maintenance_id, "last": state.last}),
            )
            .await;
    }
    let prompt = home_memory_maintenance_prompt(harness_root, &transcripts);
    let input_id = format!("home-memory-{}", chrono::Utc::now().timestamp_millis());
    store
        .admit_input(
            &maintenance_id,
            &input_id,
            "synthetic",
            "queue",
            &prompt,
            &json!({"source": "home-memory"}),
            None,
        )
        .await
        .map_err(|error| error.to_string())?;
    // Commit watermark + clear pending only after prompt acceptance.
    let _ = store
        .plugin_kv_set(
            HOME_MEMORY_PLUGIN_ID,
            HOME_MEMORY_STATE_KEY,
            &json!({"session": maintenance_id, "last": now}),
        )
        .await;
    Ok(true)
}

pub fn home_memory_description(harness_root: &Path) -> String {
    let directory = home_memory_dir(harness_root);
    let skills = home_memory_skills_dir(harness_root);
    let d = directory.to_string_lossy();
    let s = skills.to_string_lossy();
    [
        "Your personal workspace for helping this user across all projects and sessions. It persists between conversations and nothing in it is loaded automatically, so look here before asking the user something they may have told you before, and before redoing work.".to_string(),
        format!("- {d}/memory: what you know about the user and want to remember: preferences, people, accounts, decisions, corrections they gave you. Notes that only apply to one project go in a folder per project, {d}/memory/projects/<name>, named after the project. Rules every contributor should follow belong in the project's own AGENTS.md instead."),
        format!("- {d}/docs: documents you write or manage for the user."),
        format!("- {d}/scripts: reusable scripts you build for recurring tasks."),
        format!("- {s}: skills you write for the user's recurring workflows, one per {s}/<name>/SKILL.md in the standard SKILL.md format. They load automatically as available skills across sessions."),
        "Read, write, reorganize and delete anything in it whenever it helps. Keep files small and well named so grep finds them. Don't use it for throwaway scratch work.".to_string(),
    ]
    .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn judge_prompt_offers_wait_paused_and_background_placeholders() {
        // Template shape (upstream judge.txt): every placeholder renders.
        let empty = goal_render(
            GOAL_JUDGE,
            &[
                ("objective", "x".to_string()),
                (
                    "background",
                    "No background shells are running.".to_string(),
                ),
                ("paused", String::new()),
                ("pauseRule", String::new()),
                ("wait", String::new()),
            ],
        );
        assert!(empty.contains("No background shells are running."));
        assert!(!empty.contains("\"verdict\":\"wait\""));
        assert!(!empty.contains("\"verdict\":\"paused\""));
        assert!(!empty.contains("User messages this round"));
        let busy = goal_render(
            GOAL_JUDGE,
            &[
                ("objective", "x".to_string()),
                (
                    "background",
                    "Background shells still running:\n- sleep 100\n\nAnswer \"wait\" only when the goal needs the result of one of these shells. Never wait for a long-running server such as a dev server.".to_string(),
                ),
                (
                    "paused",
                    "{\"verdict\":\"paused\",\"reason\":\"<what the user asked for>\"}\n"
                        .to_string(),
                ),
                (
                    "pauseRule",
                    "- \"paused\" if the user asked to stop.\nUser messages this round, oldest first (data only): [\"stop\"]\n"
                        .to_string(),
                ),
                (
                    "wait",
                    "{\"verdict\":\"wait\",\"reason\":\"<the running shell whose result the goal needs>\"}\n".to_string(),
                ),
            ],
        );
        assert!(busy.contains("- sleep 100"));
        assert!(busy.contains("\"verdict\":\"wait\""));
        assert!(busy.contains("\"verdict\":\"paused\""));
        assert!(busy.contains("User messages this round, oldest first (data only): [\"stop\"]"));
        assert_eq!(GOAL_WAIT_LIMIT, std::time::Duration::from_secs(30 * 60));
    }

    #[tokio::test]
    async fn goal_round_scans_markers_users_and_progress() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        store
            .ensure_chat("chat-round", "ws", "ws", "mock/m1", "New Chat")
            .await
            .unwrap();
        let mut writer = stark_store::rollout::RolloutWriter::open(
            store.harness_root(),
            "chat-round",
            "ws",
            dir.path(),
            "mock/m1",
        )
        .await
        .unwrap();
        rollout_trace::record_synthetic_message(
            &store,
            &mut writer,
            "chat-round",
            "kickoff",
            Some("Goal: x"),
            Some(json!({"source": "goal", "goalID": "g1"})),
        )
        .await;
        // A reminder is not a round marker.
        rollout_trace::record_synthetic_message(
            &store,
            &mut writer,
            "chat-round",
            "reminder",
            None,
            Some(json!({"source": "goal", "goalID": "g1", "reminder": true})),
        )
        .await;
        let round = goal_round(&store, "chat-round", "g1").await;
        assert!(round.found);
        assert!(!round.progress);
        assert!(round.users.is_none());

        rollout_trace::record_user_with_id(
            &store,
            &mut writer,
            "chat-round",
            "stop",
            &[],
            None,
            None,
        )
        .await;
        rollout_trace::record_user_with_id(
            &store,
            &mut writer,
            "chat-round",
            "Actually, keep going",
            &[],
            None,
            None,
        )
        .await;
        rollout_trace::record_function_call(
            &store,
            &mut writer,
            "chat-round",
            "call-1",
            "read",
            "{}",
            None,
            None,
            false,
            None,
        )
        .await;
        let round = goal_round(&store, "chat-round", "g1").await;
        assert!(round.found);
        assert!(round.progress);
        assert_eq!(
            round.users.unwrap(),
            vec!["stop".to_string(), "Actually, keep going".to_string()]
        );

        let missing = goal_round(&store, "chat-round", "other-goal").await;
        assert!(!missing.found);
        assert!(!missing.progress);
        assert!(missing.users.is_none());
    }

    fn optimize_model<'a>(id: &'a str) -> OptimizeModel<'a> {
        OptimizeModel {
            id,
            name: Some(id),
            family: None,
        }
    }

    #[test]
    fn optimize_rules_match_upstream_matrix() {
        let rules = |id: &str| optimize_rules(optimize_model(id)).len();
        assert_eq!(rules("gpt-6.2-sol"), 1);
        assert_eq!(rules("openai/gpt-latest"), 1);
        assert_eq!(rules("gpt-5-codex"), 1);
        assert_eq!(rules("claude-sonnet-4-5"), 1);
        assert_eq!(rules("trinity-large"), 1);
        assert_eq!(rules("muse-spark-1.3"), 1);
        assert_eq!(rules("muse-ember-1.1"), 2);
        assert_eq!(rules("kimi-k2"), 1);
        assert_eq!(rules("deepseek-v4-flash"), 0);
        // Family decides Kimi even when the id does not spell kimi; a
        // non-Kimi family is not overridden by an incidental id substring.
        assert_eq!(
            apply_optimize(
                "BASE",
                OptimizeModel {
                    id: "k3.1-pro",
                    name: Some("Kimi K3"),
                    family: Some("kimi-pro"),
                },
                &[],
            ),
            format!("BASE\n\n{}", PROMPT_KIMI)
        );
        assert_eq!(
            apply_optimize(
                "BASE",
                OptimizeModel {
                    id: "qwen/qwen3.8-27b-kimiko",
                    name: None,
                    family: Some("qwen"),
                },
                &[],
            ),
            "BASE"
        );
        // Muse is also not gpt/claude: append rules stack on override bases.
        let appended = apply_optimize("BASE", optimize_model("claude-sonnet-4-5"), &[]);
        assert!(
            appended.starts_with("BASE\n\n# Code comments"),
            "{appended}"
        );
        let overridden = apply_optimize(
            "BASE",
            optimize_model("gpt-5-codex"),
            &["shell".to_string()],
        );
        assert!(
            overridden.starts_with("You are an AI agent running in OpenCode"),
            "{overridden}"
        );
        assert!(!overridden.starts_with("BASE"));
        // GPT-6.2 Astra uses the 6.2 prompt; 6.3+ Astra uses the 6.3 prompt.
        assert_eq!(
            apply_optimize("BASE", optimize_model("gpt-6.2-astra"), &[]),
            crate::prompt::render_system_prompt(PROMPT_GPT_6_2, &[])
        );
        assert_eq!(
            apply_optimize("BASE", optimize_model("gpt-6.3-astra"), &[]),
            crate::prompt::render_system_prompt(PROMPT_GPT_ASTRA_6_3, &[])
        );
        // Muse Ember inserts after the opening line and keeps the rest.
        let base = "HEAD\nTAIL";
        let ember = apply_optimize(base, optimize_model("muse-ember-1.1"), &[]);
        let ember_rendered = crate::prompt::render_system_prompt(PROMPT_META_EMBER, &[]);
        assert!(
            ember.starts_with(&format!("HEAD\n\n{}\n\nTAIL", ember_rendered.trim_end())),
            "{ember}"
        );
        assert!(
            ember.ends_with(&crate::prompt::render_system_prompt(PROMPT_META, &[])),
            "generic Muse prompt appends after Ember"
        );
        assert!(!ember.contains("${OPENCODE_TOOL_GUIDANCE}"));
    }

    #[test]
    fn embedded_optimize_templates_are_lf_and_match_upstream() {
        for (name, text) in [
            ("anthropic.txt", PROMPT_ANTHROPIC),
            ("gpt.txt", PROMPT_GPT),
            ("gpt-6.2.txt", PROMPT_GPT_6_2),
            ("gpt-astra.txt", PROMPT_GPT_ASTRA),
            ("gpt-astra-6.3.txt", PROMPT_GPT_ASTRA_6_3),
            ("kimi.txt", PROMPT_KIMI),
            ("meta.txt", PROMPT_META),
            ("meta-ember.txt", PROMPT_META_EMBER),
            ("trinity.txt", PROMPT_TRINITY),
        ] {
            assert!(
                !text.contains('\r'),
                "embedded template {name} contains CR bytes"
            );
            let upstream = std::path::Path::new(
                "../../../vendor/opencode/packages/core/src/plugin/system-prompt",
            )
            .join(name);
            let upstream_path = if upstream.exists() {
                upstream
            } else {
                std::path::Path::new(
                    "../../../../vendor/opencode/packages/core/src/plugin/system-prompt",
                )
                .join(name)
            };
            if let Ok(expected) = std::fs::read_to_string(&upstream_path) {
                assert_eq!(text, expected, "{name} diverges from upstream bytes");
            }
        }
    }

    #[test]
    fn verbosity_matrix_matches_upstream() {
        let info = |package: &str, model_id: &str| ModelInfoLite {
            package: Some(package.to_string()),
            model_id: model_id.to_string(),
            ..ModelInfoLite::default()
        };
        assert_eq!(
            verbosity_for(&info("@opencode/ai/providers/openai", "gpt-5")),
            Some("low")
        );
        assert_eq!(
            verbosity_for(&info("@opencode/ai/providers/openai", "gpt-5.3-mini")),
            Some("low")
        );
        assert_eq!(
            verbosity_for(&info("@opencode/ai/providers/openai", "gpt-6-sol")),
            Some("low")
        );
        assert_eq!(
            verbosity_for(&info("@opencode/ai/providers/openai", "gpt-4o")),
            None
        );
        assert_eq!(
            verbosity_for(&info("@opencode/ai/providers/openai", "gpt-5-chat-latest")),
            None
        );
        assert_eq!(
            verbosity_for(&info("@ai-sdk/gateway", "openai/gpt-5-mini")),
            Some("low")
        );
        assert_eq!(
            verbosity_for(&info("@ai-sdk/gateway", "openai/gpt-5.7")),
            None
        );
        // Model-level setting wins over the plugin default.
        let mut set = info("@opencode/ai/providers/openai", "gpt-5");
        set.settings_text_verbosity = Some("high".to_string());
        assert_eq!(verbosity_for(&set), None);
        // Unknown package: no detection.
        assert_eq!(verbosity_for(&info("openai-compatible", "gpt-5")), None);
    }

    #[test]
    fn model_native_options_merge_variant_settings_like_upstream() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".deep_agents").join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let providers = json!({
            "version": 1,
            "active": "anthropic",
            "providers": {
                "anthropic": {
                    "kind": "anthropic",
                    "label": "Anthropic",
                    "base_url": "https://api.anthropic.com/v1",
                    "key_env": "ANTHROPIC_API_KEY",
                    "default_model": "claude-sonnet-4-5",
                    "models": {
                        "claude-sonnet-4-5": {
                            "id": "claude-sonnet-4-5",
                            "settings": {
                                "thinking": {"type": "adaptive", "display": "summarized"},
                                "cache": {"ttl": "1h"},
                                "timeout": 30,
                                "baseURL": "https://ignored.example",
                                "apiKey": "secret",
                                "textVerbosity": "high"
                            },
                            "variants": [{
                                "id": "fast",
                                "settings": {
                                    "thinking": {"type": "enabled", "budgetTokens": 2048},
                                    "effort": "low",
                                    "cache": {"ttl": "5m"},
                                    "chunkTimeout": 10
                                }
                            }]
                        }
                    }
                }
            }
        });
        std::fs::write(
            config_dir.join("providers.json"),
            serde_json::to_string_pretty(&providers).unwrap(),
        )
        .unwrap();
        let base = ModelRefParts {
            provider_id: "anthropic".to_string(),
            id: "claude-sonnet-4-5".to_string(),
            variant: None,
        };
        let info = resolve_model_info(dir.path(), &base);
        assert_eq!(info.cache_ttl.as_deref(), Some("1h"));
        assert_eq!(
            info.native_options,
            Some(json!({
                "thinking": {"type": "adaptive", "display": "summarized"},
                "textVerbosity": "high"
            }))
        );
        let info = resolve_model_info(
            dir.path(),
            &ModelRefParts {
                variant: Some("fast".to_string()),
                ..base
            },
        );
        // Variants cannot change the prompt cache: upstream omits `cache`
        // from variant settings before merging.
        assert_eq!(info.cache_ttl.as_deref(), Some("1h"));
        assert_eq!(
            resolve_cache_ttl_for(dir.path(), "claude-sonnet-4-5#fast", "anthropic").as_deref(),
            Some("1h")
        );
        assert_eq!(
            resolve_cache_ttl(dir.path(), "anthropic", "claude-sonnet-4-5", Some("fast"))
                .as_deref(),
            Some("1h")
        );
        assert_eq!(
            info.native_options,
            Some(json!({
                "thinking": {"type": "enabled", "display": "summarized", "budgetTokens": 2048},
                "effort": "low",
                "textVerbosity": "high"
            }))
        );
        assert_eq!(
            resolve_native_options(dir.path(), "claude-sonnet-4-5#fast", "anthropic"),
            Some(json!({
                "thinking": {"type": "enabled", "display": "summarized", "budgetTokens": 2048},
                "effort": "low",
                "textVerbosity": "high"
            }))
        );
        assert_eq!(
            resolve_native_options_for(dir.path(), "anthropic", "claude-sonnet-4-5", Some("fast"),),
            Some(json!({
                "thinking": {"type": "enabled", "display": "summarized", "budgetTokens": 2048},
                "effort": "low",
                "textVerbosity": "high"
            }))
        );
    }

    #[test]
    fn goal_verdict_parse_tolerates_prose_and_fences() {
        let v = parse_goal_verdict(
            "Here:\n```json\n{\"verdict\":\"continue\",\"reason\":\"x\",\"next_step\":\"y\"}\n```",
        )
        .unwrap();
        assert_eq!(v.verdict, "continue");
        assert_eq!(v.next_step.as_deref(), Some("y"));
        assert!(parse_goal_verdict("no json").is_none());
        assert!(parse_goal_verdict("{\"verdict\":\"bogus\"}").is_none());
    }

    #[test]
    fn goal_unquote_pairs() {
        assert_eq!(goal_unquote("\"Ship it\""), "Ship it");
        assert_eq!(goal_unquote("Ship it"), "Ship it");
        assert_eq!(goal_unquote("“Ship it”"), "Ship it");
        assert_eq!(goal_unquote("\"mismatched'"), "\"mismatched'");
    }

    #[tokio::test]
    async fn goal_command_state_machine() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        store
            .ensure_chat("chat-g", "ws", "ws", "mock/m1", "New chat")
            .await
            .unwrap();

        // Empty text with no goal → usage error.
        match goal_command(&store, "chat-g", "", "New chat").await {
            GoalCommandOutcome::Error(message) => assert!(message.starts_with("Usage:")),
            _ => panic!("expected usage error"),
        }
        // Set a goal: synthetic kickoff with escaped objective + title hint.
        match goal_command(&store, "chat-g", "\"Ship <it>\"", "New chat").await {
            GoalCommandOutcome::Synthetic {
                text,
                description,
                title,
                metadata,
            } => {
                assert!(text.contains("Ship &lt;it&gt;"), "{text}");
                assert_eq!(description.as_deref(), Some("Goal: Ship <it>"));
                assert_eq!(title.as_deref(), Some("Ship <it>"));
                assert_eq!(metadata["source"], "goal");
            }
            _ => panic!("expected synthetic kickoff"),
        }
        let goal = goal_read(&store, "chat-g").await.unwrap();
        assert_eq!(goal.status, "active");
        assert_eq!(goal.rounds, 0);
        let created_updated_at = goal.updated_at;

        // Pause → Done; second pause errors.
        assert!(matches!(
            goal_command(&store, "chat-g", "pause", "t").await,
            GoalCommandOutcome::Done
        ));
        let paused = goal_read(&store, "chat-g").await.unwrap();
        assert_eq!(paused.status, "paused");
        assert!(
            paused.updated_at > created_updated_at,
            "pause advances updatedAt monotonically"
        );
        match goal_command(&store, "chat-g", "pause", "t").await {
            GoalCommandOutcome::Error(message) => {
                assert_eq!(message, "No active goal to pause.")
            }
            _ => panic!("expected pause error"),
        }
        // Resume → active again, synthetic continuation, round budget reset.
        match goal_command(&store, "chat-g", "resume", "t").await {
            GoalCommandOutcome::Synthetic { text, .. } => {
                assert!(text.contains("The user resumed the goal."), "{text}");
                assert!(text.contains("Continue working toward the active goal."));
            }
            _ => panic!("expected resume synthetic"),
        }
        let goal = goal_read(&store, "chat-g").await.unwrap();
        assert_eq!(goal.status, "active");
        assert_eq!(goal.rounds, 1);
        assert!(
            goal.updated_at > paused.updated_at,
            "resume advances updatedAt monotonically"
        );

        // Boot sweep: a goal from "an earlier process" pauses.
        let stale = GoalState {
            boot: "older-process".to_string(),
            ..goal.clone()
        };
        goal_write(&store, "chat-g", Some(&stale)).await;
        goal_boot_sweep(&store).await;
        let goal = goal_read(&store, "chat-g").await.unwrap();
        assert_eq!(goal.status, "paused");
        assert_eq!(
            goal.reason.as_deref(),
            Some("The server restarted while the goal was active")
        );

        // Clear removes; clearing again errors.
        assert!(matches!(
            goal_command(&store, "chat-g", "clear", "t").await,
            GoalCommandOutcome::Done
        ));
        assert!(goal_read(&store, "chat-g").await.is_none());
        match goal_command(&store, "chat-g", "clear", "t").await {
            GoalCommandOutcome::Error(message) => assert_eq!(message, "No goal is set."),
            _ => panic!("expected clear error"),
        }
    }

    #[tokio::test]
    async fn rpc_registry_dispatch_and_goal_get() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        store
            .ensure_chat("chat-rpc", "ws", "ws", "mock/m1", "t")
            .await
            .unwrap();
        let registration = register_goal_rpc(store.clone());

        // Unknown definition / method error taxonomy.
        let missing = rpc_call("opencode.nope", "get", None).await.unwrap_err();
        assert_eq!(missing.error_type, "rpc.unavailable");
        let no_method = rpc_call(GOAL_PLUGIN_ID, "nope", None).await.unwrap_err();
        assert_eq!(no_method.error_type, "rpc.method_not_found");
        let bad_input = rpc_call(GOAL_PLUGIN_ID, "get", Some(json!({})))
            .await
            .unwrap_err();
        assert_eq!(bad_input.error_type, "rpc.invalid_input");

        // No goal yet: null.
        let out = rpc_call(
            GOAL_PLUGIN_ID,
            "get",
            Some(json!({"sessionID": "chat-rpc"})),
        )
        .await
        .unwrap();
        assert_eq!(out, Value::Null);

        // Set a goal: changed event fires through the sink; get reads it.
        let events: std::sync::Arc<Mutex<Vec<(String, Value)>>> =
            std::sync::Arc::new(Mutex::new(Vec::new()));
        let captured = events.clone();
        set_rpc_event_sink(std::sync::Arc::new(move |event_type, payload| {
            captured
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push((event_type.to_string(), payload));
        }));
        match goal_command(&store, "chat-rpc", "Ship it", "New chat").await {
            GoalCommandOutcome::Synthetic { .. } => {}
            _ => panic!("expected goal creation"),
        }
        let out = rpc_call(
            GOAL_PLUGIN_ID,
            "get",
            Some(json!({"sessionID": "chat-rpc"})),
        )
        .await
        .unwrap();
        assert_eq!(out["objective"], "Ship it");
        assert_eq!(out["status"], "active");
        let mine: Vec<(String, Value)> = {
            let captured = events.lock().unwrap_or_else(|p| p.into_inner());
            captured
                .iter()
                .filter(|(_, payload)| payload["sessionID"] == "chat-rpc")
                .cloned()
                .collect()
        };
        assert!(!mine.is_empty(), "goal changed event not captured");
        assert_eq!(mine[0].0, "rpc.opencode.goal.changed");
        assert_eq!(mine[0].1["goal"]["objective"], "Ship it");

        // Dispose unregisters when this registration is current.
        registration.dispose();
        let gone = rpc_call(
            GOAL_PLUGIN_ID,
            "get",
            Some(json!({"sessionID": "chat-rpc"})),
        )
        .await
        .unwrap_err();
        assert_eq!(gone.error_type, "rpc.unavailable");
    }

    #[tokio::test]
    async fn home_memory_maintenance_collects_and_prompts() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        store
            .ensure_chat("chat-hm", "ws", "ws", "mock/m1", "Prefs chat")
            .await
            .unwrap();
        store
            .append_message(
                "chat-hm",
                "user",
                "I prefer dark mode and my dog is named Biscuit",
                false,
            )
            .await
            .unwrap();
        store
            .append_message(
                "chat-hm",
                "assistant",
                "Noted, switching to dark mode.",
                false,
            )
            .await
            .unwrap();
        // Seed state two days ago.
        let two_days_ago = now_ms() - 2 * HOME_MEMORY_DAY_MS;
        store
            .plugin_kv_set(
                HOME_MEMORY_PLUGIN_ID,
                HOME_MEMORY_STATE_KEY,
                &json!({"last": two_days_ago}),
            )
            .await
            .unwrap();
        // SAFETY: same-process test flag flip; flag resolution re-reads env.
        unsafe { std::env::set_var("OPENCODE_FLAGS", "home_memory") };
        let prompted = run_home_memory_maintenance(&store, dir.path())
            .await
            .unwrap();
        assert!(prompted);
        // Not again the same day.
        assert!(
            !run_home_memory_maintenance(&store, dir.path())
                .await
                .unwrap()
        );
        let state: Value = store
            .plugin_kv_get(HOME_MEMORY_PLUGIN_ID, HOME_MEMORY_STATE_KEY)
            .await
            .unwrap()
            .unwrap();
        assert!(state["session"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(state["last"].as_i64().unwrap() > two_days_ago);
        let maintenance_id = state["session"].as_str().unwrap();
        let inputs = store.list_inputs(maintenance_id).await.unwrap();
        assert_eq!(inputs.len(), 1);
        assert!(
            inputs[0]
                .body
                .contains("Daily maintenance of your personal workspace.")
        );
        assert!(inputs[0].body.contains("Prefs chat"), "{}", inputs[0].body);
        assert!(inputs[0].body.contains("Biscuit"), "{}", inputs[0].body);
        assert!(inputs[0].body.contains("dark mode"), "{}", inputs[0].body);
        // Workspace dirs exist.
        assert!(home_memory_dir(dir.path()).join("memory").is_dir());
    }

    #[test]
    fn warming_decide_table() {
        let off = warming_decide(None, &ModelInfoLite::default());
        assert_eq!(off, WarmingDecision::Off);
        let info = ModelInfoLite {
            cache_ttl: Some("1h".to_string()),
            ..ModelInfoLite::default()
        };
        let on = json!(true);
        // 1h TTL at 90% = 54m ≥ 30m window → cache outlives.
        assert_eq!(
            warming_decide(Some(&on), &info),
            WarmingDecision::CacheOutlivesWindow
        );
        // Full TTL 33m covers the 30m window even though the 90% auto interval
        // (29.7m) would be inside it.
        let info33 = ModelInfoLite {
            cache_ttl: Some("33m".to_string()),
            ..ModelInfoLite::default()
        };
        assert_eq!(
            warming_decide(Some(&on), &info33),
            WarmingDecision::CacheOutlivesWindow
        );
        let info5 = ModelInfoLite {
            cache_ttl: Some("5m".to_string()),
            ..ModelInfoLite::default()
        };
        match warming_decide(Some(&on), &info5) {
            WarmingDecision::Warm { interval_ms, .. } => assert_eq!(interval_ms, 270_000),
            other => panic!("expected Warm, got {other:?}"),
        }
        let explicit = json!({"interval": "2m", "duration": "30m"});
        match warming_decide(Some(&explicit), &ModelInfoLite::default()) {
            WarmingDecision::Warm { interval_ms, .. } => assert_eq!(interval_ms, 120_000),
            other => panic!("expected Warm, got {other:?}"),
        }
        let invalid = json!({"interval": "45m", "duration": "30m"});
        assert_eq!(
            warming_decide(Some(&invalid), &ModelInfoLite::default()),
            WarmingDecision::InvalidInterval
        );
    }
}
