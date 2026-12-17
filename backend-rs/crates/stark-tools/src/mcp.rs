//! MCP client on the official `rmcp` SDK: stdio and Streamable-HTTP.
//!
//! Config is the existing `.deep_agents/mcp_servers.json` format. Tools are
//! exposed dynamically as `mcp__<server>__<tool>` and appended to the normal
//! per-scope tool list. Calls are serialized per server and bounded.
//!
//! Layering (Codex `codex-mcp` pattern): `rmcp` owns the protocol (framing,
//! initialize handshake, pagination, sessions, notifications). Everything
//! Stark stays above it: server config, approvals, scopes, enabled/disabled
//! lists, per-run `active_mcp` deferral, catalog revision + refresh, tool
//! naming, output truncation. No `rmcp::` types leak past `McpServer`.
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/mcp/client.ts):
//! MCP Events (`io.modelcontextprotocol/events`, `events/list`,
//! `events/stream`) ride rmcp `CustomRequest`s instead of the
//! subscriptions/listen machinery: they are declared only under the
//! opt-in `mcp_events` flag, gated on the server declaring the
//! extension, and stream notifications arrive through
//! `on_custom_notification` (routed by the JSON-RPC request id in
//! `_meta.io.modelcontextprotocol/subscriptionId`). Automation
//! `event` triggers follow streams through `follow_event_stream`
//! in the scheduler runner (stark-server schedule_runner).

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::Stdio;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::truncate::truncate_tool_output;
use crate::{QuestionBroker, ToolContext, ToolErrorClass, ToolOutcome};

const CLIENT_NAME: &str = "stark-rs";
const CLIENT_VERSION: &str = "2.0.0";
const MAX_TOOLS_PER_SERVER: usize = 500;
/// Pagination guard for `tools/list` (Codex `pagination.rs` class): servers
/// must terminate, and the catalog stays bounded for provider specs.
const MAX_LIST_PAGES: usize = 100;

/// Upstream `OAuthConfig` (schema/src/mcp.ts). Stored on the server
/// config; the reactive browser flow honors client_id/callback_port/
/// redirect_uri when present (fixed-port support lands with the
/// OAuth depth slice).
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct OAuthConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_server_metadata_url: Option<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ServerConfig {
    // NOTE: `Default` derives raw zeros (approval ""), the serde path
    // applies the documented field defaults instead.
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub env_vars: Vec<String>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub bearer_token_env_var: String,
    #[serde(default)]
    pub http_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Expose this server's tools through Code Mode (default true). Set
    /// `false` to keep them as direct tool calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codemode: Option<bool>,
    #[serde(default)]
    pub enabled_tools: Vec<String>,
    #[serde(default)]
    pub disabled_tools: Vec<String>,
    #[serde(default)]
    pub approval: String,
    #[serde(default)]
    pub instructions: String,
    #[serde(default = "default_startup_timeout")]
    pub startup_timeout_sec: f64,
    #[serde(default = "default_tool_timeout")]
    pub tool_timeout_sec: f64,
    /// Upstream `disabled`: do not connect at startup (runtime
    /// `connect` overrides until restart).
    #[serde(default, skip_serializing_if = "is_false")]
    pub disabled: bool,
    /// Upstream remote `oauth` object (`oauth: false` sets
    /// `oauth_disabled`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<OAuthConfig>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub oauth_disabled: bool,
    /// Upstream remote `identity` (shared-identity token name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    /// Upstream `protocol` negotiation preference (stored; rmcp
    /// negotiates its default revision set either way — see the
    /// module divergence note).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    /// Upstream `pool` (connection sharing; single-manager Stark
    /// shares by construction — stored for config fidelity).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<bool>,
    /// Upstream `timeout.catalog` in seconds (discovery requests).
    #[serde(default = "default_startup_timeout")]
    pub catalog_timeout_sec: f64,
}

impl<'de> Deserialize<'de> for ServerConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Ok(server_config_from_value(&value))
    }
}

/// Accepts both the Stark flat shape and the upstream discriminated
/// shapes (`{type:"local", command:[...], environment, timeout{ms}}` /
/// `{type:"remote", url, headers, oauth}`) from `schema/src/mcp.ts`.
/// Unknown keys are ignored, matching upstream schema tolerance for
/// forward-compatible fields.
fn server_config_from_value(value: &Value) -> ServerConfig {
    let get = |key: &str| value.get(key);
    let text = |key: &str| {
        get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let texts = |key: &str| -> Vec<String> {
        get(key)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let record = |key: &str| -> BTreeMap<String, String> {
        get(key)
            .and_then(Value::as_object)
            .map(|object| {
                object
                    .iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default()
    };
    // command: string (Stark) or string[] (upstream local).
    let (command, mut args) = match get("command") {
        Some(Value::Array(items)) => {
            let items: Vec<String> = items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            let mut iter = items.into_iter();
            (iter.next().unwrap_or_default(), iter.collect::<Vec<_>>())
        }
        Some(Value::String(text)) => (text.clone(), Vec::new()),
        _ => (String::new(), Vec::new()),
    };
    if let Some(extra) = get("args").and_then(Value::as_array)
        && args.is_empty()
    {
        args = extra
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
    }
    let mut env = record("env");
    env.extend(record("environment"));
    let mut headers = record("http_headers");
    headers.extend(record("headers"));
    // Timeouts: upstream `timeout{startup,catalog,execution}` is ms.
    let timeout_ms = |key: &str| {
        get("timeout")
            .and_then(|t| t.get(key))
            .and_then(Value::as_f64)
            .filter(|ms| *ms > 0.0)
            .map(|ms| ms / 1000.0)
    };
    let (oauth, oauth_disabled) = match get("oauth") {
        Some(Value::Bool(false)) => (None, true),
        Some(raw) => (
            serde_json::from_value::<OAuthConfig>(raw.clone()).ok(),
            false,
        ),
        None => (None, false),
    };
    ServerConfig {
        command,
        args,
        url: text("url"),
        env,
        env_vars: texts("env_vars"),
        cwd: text("cwd"),
        bearer_token_env_var: text("bearer_token_env_var"),
        http_headers: headers,
        scopes: texts("scopes"),
        codemode: get("codemode").and_then(Value::as_bool),
        enabled_tools: texts("enabled_tools"),
        disabled_tools: texts("disabled_tools"),
        approval: get("approval")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("auto")
            .to_string(),
        instructions: text("instructions"),
        startup_timeout_sec: timeout_ms("startup")
            .or_else(|| get("startup_timeout_sec").and_then(Value::as_f64))
            .unwrap_or_else(default_startup_timeout),
        tool_timeout_sec: timeout_ms("execution")
            .or_else(|| get("tool_timeout_sec").and_then(Value::as_f64))
            .unwrap_or_else(default_tool_timeout),
        disabled: get("disabled").and_then(Value::as_bool).unwrap_or(false),
        oauth,
        oauth_disabled,
        identity: get("identity").and_then(Value::as_str).map(str::to_string),
        protocol: get("protocol").and_then(Value::as_str).map(str::to_string),
        pool: get("pool").and_then(Value::as_bool),
        catalog_timeout_sec: timeout_ms("catalog")
            .or_else(|| get("catalog_timeout_sec").and_then(Value::as_f64))
            .unwrap_or_else(default_startup_timeout),
    }
}

/// Configured MCP server names, read from `.deep_agents/mcp_servers.json`.
/// Used by the agent-definition validator so unknown servers are rejected at
/// save time instead of silently disappearing at run time.
pub fn configured_servers(root: &Path) -> Vec<String> {
    let path = root.join(".deep_agents").join("mcp_servers.json");
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<McpConfig>(&raw).ok())
        .map(|config| config.servers.keys().cloned().collect())
        .unwrap_or_default()
}

/// Configured MCP server instructions, sync, for instruction selection
/// (upstream `McpInstructions.load` reads the same server configs). Only
/// servers named in `allowed` (when given) with non-empty instructions are
/// returned; `codemode=false` suppresses the execute guidance line, exactly
/// like upstream's `Summary.codemode`.
pub fn mcp_instruction_summaries(
    root: &Path,
    allowed: Option<&[String]>,
    codemode: bool,
) -> Vec<(String, String, bool)> {
    let live = live_instructions_from_global();
    mcp_instruction_summaries_with_live(root, allowed, codemode, &live)
}

/// Negotiated initialize instructions per server from the global
/// manager (empty when no manager has been initialized).
fn live_instructions_from_global() -> BTreeMap<String, String> {
    let Some(manager) = McpManager::global() else {
        return BTreeMap::new();
    };
    let Ok(servers) = manager.servers.read() else {
        return BTreeMap::new();
    };
    servers
        .iter()
        .filter_map(|(name, server)| {
            server
                .server_instructions
                .read()
                .ok()
                .map(|guard| guard.clone())
                .filter(|text| !text.trim().is_empty())
                .map(|text| (name.clone(), text))
        })
        .collect()
}

fn mcp_instruction_summaries_with_live(
    root: &Path,
    allowed: Option<&[String]>,
    codemode: bool,
    live_map: &BTreeMap<String, String>,
) -> Vec<(String, String, bool)> {
    let path = root.join(".deep_agents").join("mcp_servers.json");
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(config) = serde_json::from_str::<McpConfig>(&raw) else {
        return Vec::new();
    };
    let allowed: Option<std::collections::HashSet<String>> =
        allowed.map(|names| names.iter().cloned().collect());
    let mut out = Vec::new();
    for (name, server) in &config.servers {
        if let Some(allowed) = &allowed
            && !allowed.contains(name)
        {
            continue;
        }
        // Negotiated initialize instructions win over config text
        // (upstream captures both, live first).
        let live = live_map.get(name).cloned();
        let instructions = live.unwrap_or_else(|| server.instructions.trim().to_string());
        if instructions.is_empty() {
            continue;
        }
        out.push((
            name.clone(),
            instructions,
            codemode && server.codemode.unwrap_or(true),
        ));
    }
    out.sort_by(|left, right| left.0.cmp(&right.0));
    out
}

fn default_startup_timeout() -> f64 {
    10.0
}
fn default_tool_timeout() -> f64 {
    60.0
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct McpConfig {
    #[serde(default)]
    servers: BTreeMap<String, ServerConfig>,
}

struct McpServer {
    name: String,
    config: ServerConfig,
    status: RwLock<String>,
    error: RwLock<String>,
    tools: RwLock<Vec<Value>>,
    /// Resource catalog entries shaped `{server,name,uri,description?,mimeType?}`.
    resources: RwLock<Vec<Value>>,
    /// Resource templates shaped `{server,name,uriTemplate,description?,mimeType?}`.
    templates: RwLock<Vec<Value>>,
    /// Prompt definitions shaped `{server,name,description?,arguments:[{name,description?,required}]}`.
    prompts: RwLock<Vec<Value>>,
    /// Served MCP skills (parsed entries with verified file digests),
    /// populated unconditionally (upstream registers skills with the MCP
    /// client).
    skills: RwLock<Vec<Value>>,
    /// Negotiated server `instructions` (initialize result), preferred
    /// over the config-file text when present.
    server_instructions: RwLock<String>,
    /// Negotiated server title (`serverInfo.title`, else name).
    server_title: RwLock<String>,
    resources_changed: Arc<AtomicBool>,
    prompts_changed: Arc<AtomicBool>,
    session: Mutex<Option<RmcpSession>>,
    /// Set by the rmcp `notifications/tools/list_changed` handler (or an
    /// "unknown tool" call failure). The background poller refreshes promptly
    /// instead of waiting for the periodic interval.
    list_changed: Arc<AtomicBool>,
    /// Runtime `connect` override: when true, a disabled config
    /// connects until restart (upstream connect semantics).
    force_connect: Arc<AtomicBool>,
    /// Transport EOF flag (client-hosted attach watcher input).
    transport_closed: Arc<AtomicBool>,
    /// A retained (saved) catalog was seeded at startup: tools are
    /// served while starting/failed/auth-required, never disabled
    /// (upstream lifecycle `retained`).
    retained_seeded: AtomicBool,
    /// Connection attempt currently in flight (revival guard).
    connecting: AtomicBool,
    failures: AtomicU64,
    retry_at: Mutex<Option<Instant>>,
    /// Elicitation bridge for the in-flight call, if any. Set while holding
    /// the session lock so a server input request is always attributed to
    /// the call that triggered it.
    elicit: Arc<Mutex<Option<ElicitBridge>>>,
    /// Last `WWW-Authenticate` challenge from a 401, reused to seed OAuth
    /// scope selection.
    auth_challenge: Mutex<Option<String>>,
    /// Catalog revision, bumped whenever the cached tool set actually
    /// changes (Codex parity with `tool_list_changes`: the revision lets
    /// the agent loop know the provider spec list is stale).
    revision: AtomicU64,
    /// Set when a `notifications/tools/list_changed` arrived (or a call
    /// failed with "unknown tool"); the background poller refreshes promptly
    /// instead of waiting for the periodic interval.
    needs_refresh: AtomicBool,
    last_refresh: Mutex<Instant>,
}

impl McpServer {
    fn new(name: String, config: ServerConfig) -> Self {
        Self {
            name,
            config,
            status: RwLock::new("starting".to_string()),
            error: RwLock::new(String::new()),
            tools: RwLock::new(Vec::new()),
            resources: RwLock::new(Vec::new()),
            templates: RwLock::new(Vec::new()),
            prompts: RwLock::new(Vec::new()),
            skills: RwLock::new(Vec::new()),
            server_instructions: RwLock::new(String::new()),
            server_title: RwLock::new(String::new()),
            resources_changed: Arc::new(AtomicBool::new(false)),
            prompts_changed: Arc::new(AtomicBool::new(false)),
            session: Mutex::new(None),
            list_changed: Arc::new(AtomicBool::new(false)),
            force_connect: Arc::new(AtomicBool::new(false)),
            transport_closed: Arc::new(AtomicBool::new(false)),
            retained_seeded: AtomicBool::new(false),
            connecting: AtomicBool::new(false),
            failures: AtomicU64::new(0),
            retry_at: Mutex::new(None),
            elicit: Arc::new(Mutex::new(None)),
            auth_challenge: Mutex::new(None),
            revision: AtomicU64::new(0),
            needs_refresh: AtomicBool::new(false),
            last_refresh: Mutex::new(Instant::now()),
        }
    }

    fn take_changed(&self) -> bool {
        self.list_changed.swap(false, Ordering::AcqRel)
    }

    fn clear_bridge(&self) -> impl Future<Output = ()> {
        let elicit = self.elicit.clone();
        async move {
            *elicit.lock().await = None;
        }
    }

    fn bump_revision(&self) {
        self.revision.fetch_add(1, Ordering::AcqRel);
    }

    fn mark_refresh_needed(&self) {
        self.needs_refresh.store(true, Ordering::Release);
    }

    fn status(&self) -> String {
        self.status
            .read()
            .map(|value| value.clone())
            .unwrap_or_else(|_| "failed".to_string())
    }

    fn set_status(&self, status: &str, error: &str) {
        let previous = self.status();
        if let Ok(mut value) = self.status.write() {
            *value = status.to_string();
        }
        if let Ok(mut value) = self.error.write() {
            *value = error.to_string();
        }
        // Upstream publishes `mcp.status.changed` when status
        // settles (connected/failed/disabled), not mid-transition.
        if previous != status && matches!(status, "connected" | "failed" | "disabled") {
            emit_mcp_bus("mcp.status.changed", json!({"server": self.name}));
        }
    }

    fn tool_count(&self) -> usize {
        self.tools.read().map(|tools| tools.len()).unwrap_or(0)
    }
}

/// Bridge between an in-flight MCP call and the elicitation handler: the
/// handler answers server input requests through the normal question broker
/// (same UX as approvals), attributed to the originating chat/scope.
/// Non-interactive agents (subagents) always decline instead of blocking.
#[derive(Clone)]
struct ElicitBridge {
    broker: Arc<QuestionBroker>,
    chat_id: String,
    server: String,
    tool: String,
    interactive: bool,
}

/// One broker question per requested-schema property (upstream builds
/// one form field per property): enum/boolean fields become options,
/// free fields take custom text.
fn elicitation_questions(schema: &Value, message: &str, bridge: &ElicitBridge) -> Vec<Value> {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    properties
        .iter()
        .map(|(key, property)| {
            let label = property
                .get("title")
                .or_else(|| property.get("description"))
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .unwrap_or(key.as_str())
                .to_string();
            let mut question = json!({
                "id": key,
                "question": label,
                "header": bridge.server,
                "detail": format!("{message}\n{} for '{}'.", if required.contains(&key.as_str()) { "Required:" } else { "Optional:" }, bridge.tool),
            });
            if let Some(options) = elicitation_options(property) {
                question["options"] = Value::Array(
                    options
                        .iter()
                        .map(|value| Value::String(elicitation_display(value)))
                        .collect(),
                );
            }
            question
        })
        .collect()
}

/// Enum values from `enum`, `const`, or single-value anyOf/oneOf branches.
fn elicitation_options(property: &Value) -> Option<Vec<Value>> {
    if let Some(values) = property.get("enum").and_then(Value::as_array) {
        return Some(values.clone());
    }
    if let Some(value) = property.get("const") {
        return Some(vec![value.clone()]);
    }
    for combinator in ["anyOf", "oneOf"] {
        if let Some(branches) = property.get(combinator).and_then(Value::as_array) {
            let mut values = Vec::new();
            for branch in branches {
                if let Some(value) = branch.get("const") {
                    values.push(value.clone());
                } else if let Some(enum_values) = branch.get("enum").and_then(Value::as_array) {
                    values.extend(enum_values.iter().cloned());
                } else if branch.get("type").and_then(Value::as_str) == Some("boolean") {
                    values.push(json!(true));
                    values.push(json!(false));
                }
            }
            if !values.is_empty() {
                return Some(values);
            }
        }
    }
    if property.get("type").and_then(Value::as_str) == Some("boolean") {
        return Some(vec![json!(true), json!(false)]);
    }
    None
}

fn elicitation_display(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(flag) => flag.to_string(),
        other => other.to_string(),
    }
}

/// Converts broker answers back into typed elicitation content:
/// selected option text maps to the matching enum value; custom text
/// is parsed per the property type (integer/number/boolean/JSON).
fn elicitation_values(answers: &[Value], schema: &Value) -> serde_json::Map<String, Value> {
    let mut values = serde_json::Map::new();
    let properties = schema.get("properties").and_then(Value::as_object);
    for answer in answers {
        let Some(key) = answer.get("id").and_then(Value::as_str) else {
            continue;
        };
        let property = properties.and_then(|props| props.get(key));
        let selected = answer
            .get("selected")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .and_then(Value::as_str)
            .map(str::to_string);
        let custom = answer
            .get("custom")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string);
        let value = if let Some(selected) = selected {
            match property.and_then(elicitation_options) {
                Some(options) => options
                    .iter()
                    .find(|option| elicitation_display(option) == selected)
                    .cloned()
                    .unwrap_or_else(|| Value::String(selected)),
                None => Value::String(selected),
            }
        } else if let Some(custom) = custom {
            elicitation_parse_typed(&custom, property)
        } else {
            continue;
        };
        values.insert(key.to_string(), value);
    }
    values
}

fn elicitation_parse_typed(text: &str, property: Option<&Value>) -> Value {
    match property.and_then(|p| p.get("type")).and_then(Value::as_str) {
        Some("integer") => text
            .parse::<i64>()
            .map(Value::from)
            .unwrap_or_else(|_| Value::String(text.to_string())),
        Some("number") => text
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(text.to_string())),
        Some("boolean") => match text.to_ascii_lowercase().as_str() {
            "true" | "yes" => Value::Bool(true),
            "false" | "no" => Value::Bool(false),
            _ => Value::String(text.to_string()),
        },
        Some("array" | "object") => {
            serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string()))
        }
        _ => Value::String(text.to_string()),
    }
}

/// MCP Events (SEP-3415) extension id.
pub const EVENTS_EXTENSION_ID: &str = "io.modelcontextprotocol/events";
/// `_meta` subscription id key naming the stream's request id.
pub const SUBSCRIPTION_ID_KEY: &str = "io.modelcontextprotocol/subscriptionId";

/// One open `events/stream` following task (upstream `OpenStream`):
/// events are pushed here; the silence deadline uses `heard`
/// pulses (sliding 1-slot like upstream `Queue.sliding(1)`).
pub struct OpenEventStream {
    pub queue: tokio::sync::mpsc::UnboundedSender<crate::mcp_events::EventMessage>,
    pub heard: Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    pub silence: std::sync::Mutex<Duration>,
    /// Owning server (for bus publishing).
    pub server: String,
}

/// Bus publish hook (upstream `bus.publish` for MCP lifecycle and
/// experimental event events). The server registers one that
/// republishes onto the global event feed; tools stays
/// transport-agnostic (layering: stark-tools < stark-server).
pub type McpBusHook = Arc<dyn Fn(String, Value) + Send + Sync>;

fn mcp_bus_hook() -> &'static std::sync::Mutex<Option<McpBusHook>> {
    static HOOK: OnceLock<std::sync::Mutex<Option<McpBusHook>>> = OnceLock::new();
    HOOK.get_or_init(|| std::sync::Mutex::new(None))
}

pub fn set_mcp_bus_hook(hook: McpBusHook) {
    if let Ok(mut slot) = mcp_bus_hook().lock() {
        *slot = Some(hook);
    }
}

pub(crate) fn emit_mcp_bus(event_type: &str, data: Value) {
    let hook = mcp_bus_hook()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    if let Some(hook) = hook {
        hook(event_type.to_string(), data);
    }
}

pub(crate) fn event_streams()
-> &'static std::sync::Mutex<std::collections::HashMap<String, Arc<OpenEventStream>>> {
    static STREAMS: OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, Arc<OpenEventStream>>>,
    > = OnceLock::new();
    STREAMS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

pub(crate) fn pulse_event_stream(request_id: &str) {
    let streams = event_streams().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(stream) = streams.get(request_id) {
        let mut slot = stream.heard.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(sender) = slot.take() {
            let _ = sender.send(());
        }
    }
}

/// rmcp client handler: advertises our identity + form/url elicitation,
/// and records catalog invalidations. Stateless besides shared flags;
/// all Stark policy lives above.
#[derive(Clone)]
pub(crate) struct StarkMcpHandler {
    changed: Arc<AtomicBool>,
    resources_changed: Arc<AtomicBool>,
    prompts_changed: Arc<AtomicBool>,
    elicit: Arc<Mutex<Option<ElicitBridge>>>,
}

impl rmcp::ClientHandler for StarkMcpHandler {
    fn get_info(&self) -> rmcp::model::ClientConfig {
        let mut capabilities = rmcp::model::ClientCapabilities::builder();
        capabilities.elicitation = Some(
            rmcp::model::ElicitationCapability::new()
                .with_form(rmcp::model::FormElicitationCapability::new())
                .with_url(rmcp::model::UrlElicitationCapability::new()),
        );
        // Skills and events extensions are always declared; apps stays behind
        // the `mcp_apps` flag (upstream Mcp.layer options).
        let mut extensions = rmcp::model::ExtensionCapabilities::new();
        extensions.insert(
            rmcp::model::SKILLS_EXTENSION_ID.to_string(),
            serde_json::Map::new(),
        );
        if stark_config::flags::enabled("mcp_apps") {
            let mut ui_caps = serde_json::Map::new();
            ui_caps.insert(
                "mimeTypes".to_string(),
                json!(["text/html;profile=mcp-app"]),
            );
            extensions.insert("io.modelcontextprotocol/ui".to_string(), ui_caps);
        }
        extensions.insert(
            "io.modelcontextprotocol/events".to_string(),
            serde_json::Map::new(),
        );
        capabilities.extensions = Some(extensions);
        rmcp::model::ClientConfig::new(
            capabilities.build(),
            rmcp::model::Implementation::new(CLIENT_NAME, CLIENT_VERSION),
        )
    }

    fn on_tool_list_changed(
        &self,
        _context: rmcp::service::NotificationContext<rmcp::service::RoleClient>,
    ) -> impl Future<Output = ()> + rmcp::service::MaybeSendFuture + '_ {
        self.changed.store(true, Ordering::Release);
        std::future::ready(())
    }

    fn on_resource_list_changed(
        &self,
        _context: rmcp::service::NotificationContext<rmcp::service::RoleClient>,
    ) -> impl Future<Output = ()> + rmcp::service::MaybeSendFuture + '_ {
        self.resources_changed.store(true, Ordering::Release);
        std::future::ready(())
    }

    fn on_prompt_list_changed(
        &self,
        _context: rmcp::service::NotificationContext<rmcp::service::RoleClient>,
    ) -> impl Future<Output = ()> + rmcp::service::MaybeSendFuture + '_ {
        self.prompts_changed.store(true, Ordering::Release);
        std::future::ready(())
    }

    async fn on_custom_notification(
        &self,
        notification: rmcp::model::CustomNotification,
        _context: rmcp::service::NotificationContext<rmcp::service::RoleClient>,
    ) {
        crate::mcp_events::route_event_notification(&notification);
    }

    async fn create_elicitation(
        &self,
        request: rmcp::model::ElicitRequestParams,
        _context: rmcp::service::RequestContext<rmcp::service::RoleClient>,
    ) -> Result<rmcp::model::ElicitResult, rmcp::model::ErrorData> {
        use rmcp::model::ElicitRequestParams::*;
        let bridge = self.elicit.lock().await.clone();
        let Some(bridge) = bridge else {
            // No call in flight to attribute the request to: decline so the
            // server continues without input (rmcp's safe default).
            return Ok(rmcp::model::ElicitResult::new(
                rmcp::model::ElicitationAction::Decline,
            ));
        };
        // DIVERGES FROM vendor/opencode (packages/core/src/tool/mcp.ts):
        // subagents run non-interactively, so decline immediately
        // instead of blocking on a question nobody answers (upstream
        // session forms).
        if !bridge.interactive {
            return Ok(rmcp::model::ElicitResult::new(
                rmcp::model::ElicitationAction::Decline,
            ));
        }
        match request {
            FormElicitationParams {
                message,
                requested_schema,
                ..
            } => {
                let schema =
                    serde_json::to_value(&requested_schema).unwrap_or(serde_json::Value::Null);
                let questions = elicitation_questions(&schema, &message, &bridge);
                if questions.is_empty() {
                    return Ok(rmcp::model::ElicitResult::new(
                        rmcp::model::ElicitationAction::Accept,
                    )
                    .with_content(Value::Object(serde_json::Map::new())));
                }
                let answers = match bridge.broker.ask(&bridge.chat_id, questions, 180).await {
                    Ok(answers) => answers,
                    // Unanswered (timeout/cancel): cancel, like upstream's
                    // unanswered form state.
                    Err(_) => {
                        return Ok(rmcp::model::ElicitResult::new(
                            rmcp::model::ElicitationAction::Cancel,
                        ));
                    }
                };
                let values = elicitation_values(&answers, &schema);
                Ok(
                    rmcp::model::ElicitResult::new(rmcp::model::ElicitationAction::Accept)
                        .with_content(Value::Object(values)),
                )
            }
            UrlElicitationParams { message, url, .. } => {
                // URL mode (upstream external form field): the user
                // completes the flow at the URL, then confirms here.
                // DIVERGES FROM vendor/opencode
                // (packages/core/src/mcp/client.ts): rmcp's client
                // handler has no completion-notification channel, so
                // confirmation settles the elicitation.
                let question = json!({
                    "id": "mcp-elicit-url",
                    "question": message,
                    "header": format!("{} is requesting input", bridge.server),
                    "detail": format!(
                        "Open this URL from MCP server '{}' to continue, then choose Done:\n{}",
                        bridge.server, url
                    ),
                    "options": ["Done", "Cancel"],
                });
                let answers = match bridge
                    .broker
                    .ask(&bridge.chat_id, vec![question], 180)
                    .await
                {
                    Ok(answers) => answers,
                    Err(_) => {
                        return Ok(rmcp::model::ElicitResult::new(
                            rmcp::model::ElicitationAction::Cancel,
                        ));
                    }
                };
                let done = answers.iter().any(|answer| {
                    answer
                        .get("selected")
                        .and_then(Value::as_array)
                        .is_some_and(|selected| {
                            selected.iter().any(|value| {
                                value
                                    .as_str()
                                    .is_some_and(|v| v.eq_ignore_ascii_case("done"))
                            })
                        })
                });
                Ok(rmcp::model::ElicitResult::new(if done {
                    rmcp::model::ElicitationAction::Accept
                } else {
                    rmcp::model::ElicitationAction::Cancel
                }))
            }
            _ => Ok(rmcp::model::ElicitResult::new(
                rmcp::model::ElicitationAction::Decline,
            )),
        }
    }
}

/// MCP client transport over an accepted WebSocket (upstream
/// `socket-client.ts`): one JSON-RPC message per text frame, no
/// batching. Invalid frames are dropped and the connection stays
/// open; a closed incoming channel ends the session (nothing is
/// replayed after a disconnect — a reconnect starts fresh).
pub struct WsClientTransport {
    outgoing: tokio::sync::mpsc::UnboundedSender<String>,
    incoming: tokio::sync::mpsc::UnboundedReceiver<String>,
    closed: bool,
    closed_flag: Arc<AtomicBool>,
}

impl WsClientTransport {
    pub fn closed_flag(&self) -> Arc<AtomicBool> {
        self.closed_flag.clone()
    }

    pub fn new(
        outgoing: tokio::sync::mpsc::UnboundedSender<String>,
        incoming: tokio::sync::mpsc::UnboundedReceiver<String>,
    ) -> Self {
        Self {
            outgoing,
            incoming,
            closed: false,
            closed_flag: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl rmcp::transport::Transport<rmcp::service::RoleClient> for WsClientTransport {
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: rmcp::service::TxJsonRpcMessage<rmcp::service::RoleClient>,
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send + 'static {
        let outgoing = self.outgoing.clone();
        let closed = self.closed;
        async move {
            if closed {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "transport closed",
                ));
            }
            let text = serde_json::to_string(&item)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
            outgoing
                .send(text)
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "socket closed"))
        }
    }

    async fn receive(
        &mut self,
    ) -> Option<rmcp::service::RxJsonRpcMessage<rmcp::service::RoleClient>> {
        loop {
            let Some(text) = self.incoming.recv().await else {
                self.closed_flag.store(true, Ordering::Release);
                return None;
            };
            match serde_json::from_str::<rmcp::service::RxJsonRpcMessage<rmcp::service::RoleClient>>(
                &text,
            ) {
                Ok(message) => return Some(message),
                Err(error) => {
                    tracing::debug!("[mcp] invalid client-mcp frame dropped: {error}");
                    continue;
                }
            }
        }
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.closed = true;
        self.closed_flag.store(true, Ordering::Release);
        Ok(())
    }
}

/// One live rmcp connection. Stored in `McpServer`; dropping it tears down
/// the transport (stdio child included) via rmcp's own cleanup, which
/// SIGTERMs before killing, matching the old graceful shutdown.
pub(crate) struct RmcpSession {
    pub(crate) service: rmcp::service::RunningService<rmcp::service::RoleClient, StarkMcpHandler>,
}

/// Connect outcome: either a live session or a discovered OAuth challenge.
/// HTTP 401 surfaces as `AuthRequired` (reactive discovery, matching the
/// official SDK examples); stdio servers never produce it.
enum ConnectError {
    Failed(String),
    AuthRequired { challenge: Option<String> },
}

impl ConnectError {
    fn message(&self) -> String {
        match self {
            ConnectError::Failed(error) => error.clone(),
            ConnectError::AuthRequired { .. } => {
                "MCP server requires OAuth authorization (HTTP 401)".to_string()
            }
        }
    }
}

/// Classify an rmcp serve error: `StreamableHttpError::AuthRequired`
/// displays as `authorization required: <WWW-Authenticate>`.
fn classify_connect_error(error: String) -> ConnectError {
    if let Some(challenge) = error.strip_prefix("authorization required: ") {
        let challenge = challenge.trim();
        return ConnectError::AuthRequired {
            challenge: (!challenge.is_empty()).then(|| challenge.to_string()),
        };
    }
    ConnectError::Failed(error)
}

/// Connect a server with the rmcp SDK (pure replacement: stdio child process
/// or Streamable HTTP with sessions). The initialize handshake runs inside
/// `serve`. Stark specifics preserved: `cmd /C` shim, secrets scrubbing,
/// cwd, env allowlist, bearer token, custom headers.
async fn connect_session(
    config: &ServerConfig,
    changed: Arc<AtomicBool>,
    resources_changed: Arc<AtomicBool>,
    prompts_changed: Arc<AtomicBool>,
    elicit: Arc<Mutex<Option<ElicitBridge>>>,
) -> Result<RmcpSession, ConnectError> {
    use rmcp::ServiceExt as _;
    let handler = StarkMcpHandler {
        changed,
        resources_changed,
        prompts_changed,
        elicit,
    };
    if !config.url.trim().is_empty() {
        let mut http_config =
            rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(
                config.url.clone(),
            );
        if !config.bearer_token_env_var.trim().is_empty() {
            let token = std::env::var(config.bearer_token_env_var.trim()).unwrap_or_default();
            if !token.is_empty() {
                http_config = http_config.auth_header(token);
            }
        }
        if !config.http_headers.is_empty() {
            let mut headers = HashMap::new();
            for (name, value) in &config.http_headers {
                let name =
                    http::HeaderName::from_str(&name.to_ascii_lowercase()).map_err(|error| {
                        ConnectError::Failed(format!("invalid MCP header '{name}': {error}"))
                    })?;
                let value = http::HeaderValue::from_str(value).map_err(|error| {
                    ConnectError::Failed(format!("invalid MCP header value for '{name}': {error}"))
                })?;
                headers.insert(name, value);
            }
            http_config = http_config.custom_headers(headers);
        }
        let transport = rmcp::transport::StreamableHttpClientTransport::from_config(http_config);
        let service = handler
            .serve(transport)
            .await
            .map_err(|error| classify_connect_error(error.to_string()))?;
        return Ok(RmcpSession { service });
    }
    if config.command.trim().is_empty() {
        return Err(ConnectError::Failed(
            "stdio MCP server requires 'command'".to_string(),
        ));
    }
    let mut command = if needs_cmd_shim(&config.command) {
        let mut command = Command::new("cmd");
        command.arg("/C").arg(&config.command);
        command
    } else {
        Command::new(&config.command)
    };
    command.args(&config.args);
    command.stdin(Stdio::piped());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.kill_on_drop(true);
    // MCP servers inherit the parent env by default. Strip secrets first;
    // only explicitly configured env (config.env / config.env_vars) is
    // re-added below, so a server only gets what its config allows.
    stark_sandbox::secrets::scrub_tokio_command(&mut command);
    if !config.cwd.trim().is_empty() {
        command.current_dir(&config.cwd);
    }
    for (key, value) in &config.env {
        command.env(key, value);
    }
    for key in &config.env_vars {
        if let Ok(value) = std::env::var(key) {
            command.env(key, value);
        }
    }
    let (transport, stderr) = rmcp::transport::TokioChildProcess::builder(command)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| ConnectError::Failed(error.to_string()))?;
    if let Some(stderr) = stderr {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::debug!("[mcp] {line}");
            }
        });
    }
    let service = handler
        .serve(transport)
        .await
        .map_err(|error| ConnectError::Failed(error.to_string()))?;
    Ok(RmcpSession { service })
}

/// Retained-catalog TTL (upstream `SAVED_TTL_MS`, 30 days).
const RETAINED_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// Upstream `resilience.savedKey`: sha256 over canonical JSON of only
/// the fields that can change which tools/instructions a server
/// returns (transport timeouts/protocol/oauth/disabled/pool nulled).
fn retained_key(config: &ServerConfig) -> String {
    use sha2::Digest as _;
    let non_empty = |map: &BTreeMap<String, String>| -> Value {
        if map.is_empty() {
            Value::Null
        } else {
            serde_json::to_value(map).unwrap_or(Value::Null)
        }
    };
    let mut fields: BTreeMap<String, Value> = BTreeMap::new();
    fields.insert("workspaceID".to_string(), Value::Null);
    if config.url.trim().is_empty() {
        fields.insert("type".to_string(), json!("local"));
        let mut command = vec![Value::String(config.command.clone())];
        command.extend(config.args.iter().map(|arg| Value::String(arg.clone())));
        fields.insert("command".to_string(), Value::Array(command));
        fields.insert(
            "cwd".to_string(),
            if config.cwd.is_empty() {
                Value::Null
            } else {
                json!(config.cwd)
            },
        );
        fields.insert("environment".to_string(), non_empty(&config.env));
        fields.insert("codemode".to_string(), Value::Null);
    } else {
        fields.insert("type".to_string(), json!("remote"));
        fields.insert("url".to_string(), json!(config.url));
        fields.insert("credential".to_string(), Value::Null);
        fields.insert("headers".to_string(), non_empty(&config.http_headers));
        fields.insert(
            "codemode".to_string(),
            Value::Bool(config.codemode.unwrap_or(true)),
        );
    }
    for key in ["timeout", "protocol", "disabled", "pool", "oauth"] {
        fields.insert(key.to_string(), Value::Null);
    }
    let canonical =
        serde_json::to_string(&Value::Object(fields.into_iter().collect())).unwrap_or_default();
    let digest = sha2::Sha256::digest(canonical.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn retained_path(root: &Path, key: &str) -> std::path::PathBuf {
    root.join(".deep_agents")
        .join("mcp")
        .join("retained")
        .join(format!("{key}.json"))
}

/// Persists a successful catalog listing (upstream `encodeSaved` at
/// `mcp/tools/<hash>`). Identity servers save nothing upstream, and
/// neither do we.
fn save_retained(root: &Path, config: &ServerConfig, tools: &[Value], instructions: Option<&str>) {
    if config.identity.is_some() {
        return;
    }
    let key = retained_key(config);
    let path = retained_path(root, &key);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut saved = json!({
        "updated": chrono::Utc::now().timestamp_millis(),
        "tools": tools,
    });
    if let Some(instructions) = instructions.filter(|text| !text.trim().is_empty()) {
        saved["instructions"] = json!(instructions);
    }
    if let Ok(text) = serde_json::to_string(&saved) {
        let _ = std::fs::write(&path, text);
    }
}

/// Loads a retained listing younger than the TTL.
fn load_retained(root: &Path, config: &ServerConfig) -> Option<(Vec<Value>, Option<String>)> {
    let path = retained_path(root, &retained_key(config));
    let raw = std::fs::read_to_string(path).ok()?;
    let saved: Value = serde_json::from_str(&raw).ok()?;
    let updated = saved.get("updated").and_then(Value::as_i64)?;
    if chrono::Utc::now().timestamp_millis() - updated > RETAINED_TTL_MS {
        return None;
    }
    let tools = saved
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let instructions = saved
        .get("instructions")
        .and_then(Value::as_str)
        .map(str::to_string);
    Some((tools, instructions))
}

/// Drops retained files past the TTL (upstream `prune`).
fn prune_retained(root: &Path) {
    let dir = root.join(".deep_agents").join("mcp").join("retained");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let now = chrono::Utc::now().timestamp_millis();
    for entry in entries.flatten() {
        let path = entry.path();
        let keep = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|saved| saved.get("updated").and_then(Value::as_i64))
            .is_some_and(|updated| now - updated <= RETAINED_TTL_MS);
        if !keep {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Seeds a server's caches from its retained listing, when present.
fn seed_retained(root: &Path, server: &Arc<McpServer>) {
    let Some((tools, instructions)) = load_retained(root, &server.config) else {
        return;
    };
    if tools.is_empty() && instructions.is_none() {
        return;
    }
    if let Ok(mut guard) = server.tools.write() {
        *guard = tools;
    }
    if let Some(instructions) = &instructions
        && let Ok(mut guard) = server.server_instructions.write()
    {
        *guard = instructions.clone();
    }
    server.retained_seeded.store(true, Ordering::Release);
}

/// Upstream `nextRetry` backoff: 1s doubling to a 10s cap. A
/// never-connected server uses the cold-start schedule instead
/// (2s ×4^n, six retries) — see `record_connect_failure`.
fn record_connect_failure(server: &Arc<McpServer>, ever_connected: bool) {
    let failures = server.failures.fetch_add(1, Ordering::AcqRel) + 1;
    let delay_ms = if ever_connected {
        (1_000u64 << (failures - 1).min(3)).min(10_000)
    } else if failures > 6 {
        // Cold-start retries exhausted: no automatic revival.
        if let Ok(mut guard) = server.retry_at.try_lock() {
            *guard = None;
        }
        return;
    } else {
        2_000u64 * 4u64.pow((failures - 1).min(5) as u32)
    };
    if let Ok(mut guard) = server.retry_at.try_lock() {
        *guard = Some(Instant::now() + Duration::from_millis(delay_ms));
    }
}

fn record_connect_success(server: &Arc<McpServer>) {
    server.failures.store(0, Ordering::Release);
    if let Ok(mut guard) = server.retry_at.try_lock() {
        *guard = None;
    }
}

/// Install a connected session: list tools (paginated), refresh the cache,
/// bump the revision only when the name set changed. Shared by initial
/// connect and the OAuth authorize path.
async fn install_session(
    server: &Arc<McpServer>,
    session: RmcpSession,
    root: &Path,
) -> Result<bool, String> {
    if let Some(info) = session.service.peer_info() {
        if let Some(instructions) = &info.instructions
            && let Ok(mut guard) = server.server_instructions.write()
        {
            *guard = instructions.clone();
        }
        let title = info
            .server_info
            .as_ref()
            .map(|implementation| {
                implementation
                    .title
                    .clone()
                    .unwrap_or_else(|| implementation.name.clone())
            })
            .unwrap_or_else(|| server.name.clone());
        if let Ok(mut guard) = server.server_title.write() {
            *guard = title;
        }
    }
    let tools = list_all_tools(&session.service).await?;
    let (resources, templates, prompts) = list_catalogs(&server.name, &session.service).await;
    if let Ok(mut guard) = server.resources.write() {
        *guard = resources;
    }
    if let Ok(mut guard) = server.templates.write() {
        *guard = templates;
    }
    if let Ok(mut guard) = server.prompts.write() {
        *guard = prompts;
    }
    {
        let served = list_served_skills(&server.name, &session.service).await;
        if let Ok(mut guard) = server.skills.write() {
            *guard = served;
        }
    }
    {
        let mut guard = server.session.lock().await;
        *guard = Some(session);
    }
    let changed = {
        let current = server
            .tools
            .read()
            .map(|tools| tools.clone())
            .unwrap_or_default();
        tool_names_changed(&current, &tools)
    };
    if changed {
        if let Ok(mut current) = server.tools.write() {
            *current = tools.into_iter().take(MAX_TOOLS_PER_SERVER).collect();
        }
        server.bump_revision();
    }
    // Persist the retained listing for the next process / outage.
    {
        let snapshot = server
            .tools
            .read()
            .map(|tools| tools.clone())
            .unwrap_or_default();
        let instructions = server
            .server_instructions
            .read()
            .ok()
            .map(|guard| guard.clone())
            .filter(|text| !text.trim().is_empty());
        save_retained(root, &server.config, &snapshot, instructions.as_deref());
    }
    server.retained_seeded.store(true, Ordering::Release);
    {
        let mut last = server.last_refresh.lock().await;
        *last = Instant::now();
    }
    if server.take_changed() {
        server.mark_refresh_needed();
    }
    server.set_status("connected", "");
    Ok(changed)
}

/// Paginated `tools/list` (Codex `pagination.rs` class): cursor loop with
/// page and item caps so a hostile or huge catalog cannot grow the provider
/// spec list without bound. Returns raw tool definitions; Stark naming,
/// filtering, and truncation stay downstream.
async fn list_all_tools(
    service: &rmcp::service::RunningService<rmcp::service::RoleClient, StarkMcpHandler>,
) -> Result<Vec<Value>, String> {
    let mut tools = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_LIST_PAGES {
        let page = retry_mcp_read(|| async {
            let mut params = rmcp::model::PaginatedRequestParams::default();
            params.cursor = cursor.clone();
            service
                .list_tools(Some(params))
                .await
                .map_err(|error| error.to_string())
        })
        .await?;
        for tool in page.tools {
            if tools.len() >= MAX_TOOLS_PER_SERVER {
                break;
            }
            tools.push(serde_json::to_value(&tool).map_err(|error| error.to_string())?);
        }
        cursor = page.next_cursor;
        if cursor.is_none() || tools.len() >= MAX_TOOLS_PER_SERVER {
            break;
        }
    }
    Ok(tools)
}

/// Shapes one raw rmcp resource/template/prompt entry into the upstream
/// schema fields (`Mcp.Resource`/`ResourceTemplate`/`Prompt`).
fn shape_catalog_entry(server_name: &str, raw: &Value, uri_key: &str) -> Value {
    let mut entry = json!({
        "server": server_name,
        "name": raw.get("name").and_then(Value::as_str).unwrap_or_default(),
        uri_key: raw.get(if uri_key == "uriTemplate" { "uriTemplate" } else { "uri" }).and_then(Value::as_str).unwrap_or_default(),
    });
    if let Some(description) = raw.get("description").and_then(Value::as_str) {
        entry["description"] = json!(description);
    }
    if let Some(mime) = raw.get("mimeType").and_then(Value::as_str) {
        entry["mimeType"] = json!(mime);
    }
    entry
}

/// Best-effort paginated `resources/list` + `resources/templates/list` +
/// `prompts/list`: servers that do not offer a surface yield empty lists
/// (upstream connection refresh treats each surface independently).
async fn list_catalogs(
    server_name: &str,
    service: &rmcp::service::RunningService<rmcp::service::RoleClient, StarkMcpHandler>,
) -> (Vec<Value>, Vec<Value>, Vec<Value>) {
    let mut resources = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_LIST_PAGES {
        match retry_mcp_read(|| async {
            let mut params = rmcp::model::PaginatedRequestParams::default();
            params.cursor = cursor.clone();
            service
                .list_resources(Some(params))
                .await
                .map_err(|error| error.to_string())
        })
        .await
        {
            Ok(page) => {
                for resource in &page.resources {
                    if resources.len() >= MAX_TOOLS_PER_SERVER {
                        break;
                    }
                    if let Ok(raw) = serde_json::to_value(resource) {
                        resources.push(shape_catalog_entry(server_name, &raw, "uri"));
                    }
                }
                cursor = page.next_cursor;
                if cursor.is_none() || resources.len() >= MAX_TOOLS_PER_SERVER {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let mut templates = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_LIST_PAGES {
        match retry_mcp_read(|| async {
            let mut params = rmcp::model::PaginatedRequestParams::default();
            params.cursor = cursor.clone();
            service
                .list_resource_templates(Some(params))
                .await
                .map_err(|error| error.to_string())
        })
        .await
        {
            Ok(page) => {
                for template in &page.resource_templates {
                    if templates.len() >= MAX_TOOLS_PER_SERVER {
                        break;
                    }
                    if let Ok(raw) = serde_json::to_value(template) {
                        templates.push(shape_catalog_entry(server_name, &raw, "uriTemplate"));
                    }
                }
                cursor = page.next_cursor;
                if cursor.is_none() || templates.len() >= MAX_TOOLS_PER_SERVER {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let mut prompts = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_LIST_PAGES {
        match retry_mcp_read(|| async {
            let mut params = rmcp::model::PaginatedRequestParams::default();
            params.cursor = cursor.clone();
            service
                .list_prompts(Some(params))
                .await
                .map_err(|error| error.to_string())
        })
        .await
        {
            Ok(page) => {
                for prompt in &page.prompts {
                    if prompts.len() >= MAX_TOOLS_PER_SERVER {
                        break;
                    }
                    if let Ok(raw) = serde_json::to_value(prompt) {
                        let mut entry = json!({
                            "server": server_name,
                            "name": raw.get("name").and_then(Value::as_str).unwrap_or_default(),
                        });
                        if let Some(description) = raw.get("description").and_then(Value::as_str) {
                            entry["description"] = json!(description);
                        }
                        let arguments = raw
                            .get("arguments")
                            .and_then(Value::as_array)
                            .map(|items| {
                                items
                                    .iter()
                                    .map(|item| {
                                        let mut argument = json!({
                                            "name": item.get("name").and_then(Value::as_str).unwrap_or_default(),
                                            "required": item.get("required").and_then(Value::as_bool).unwrap_or(false),
                                        });
                                        if let Some(description) =
                                            item.get("description").and_then(Value::as_str)
                                        {
                                            argument["description"] = json!(description);
                                        }
                                        argument
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        entry["arguments"] = json!(arguments);
                        prompts.push(entry);
                    }
                }
                cursor = page.next_cursor;
                if cursor.is_none() || prompts.len() >= MAX_TOOLS_PER_SERVER {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    (resources, templates, prompts)
}

/// Parses one listed skill entry into a served entry (upstream
/// `parseEntry`): files are the resources under the skill's folder
/// with safe relative paths; `SKILL.md` must be listed; `dynamic`
/// resource sets are rejected. Version is the upstream sha256 over
/// server + uri + sorted file uri/digest pairs.
fn parse_served_skill(server_name: &str, raw: &Value) -> Option<Value> {
    let uri = raw.get("uri").and_then(Value::as_str)?;
    let resources = raw.get("resources")?;
    if resources.as_str() == Some("dynamic") {
        return None;
    }
    let files = resources.as_array()?;
    let root_end = uri.rfind('/')? + 1;
    let root = &uri[..root_end];
    let mut listed: Vec<Value> = Vec::new();
    for resource in files {
        let Some(resource_uri) = resource.get("uri").and_then(Value::as_str) else {
            continue;
        };
        let Some(rel) = resource_uri.strip_prefix(root) else {
            continue;
        };
        if rel.is_empty()
            || rel.starts_with('/')
            || rel
                .split('/')
                .any(|seg| seg.is_empty() || seg == ".." || seg == ".")
        {
            continue;
        }
        listed.push(json!({
            "path": rel,
            "uri": resource_uri,
            "digest": resource.get("digest").and_then(Value::as_str).unwrap_or_default(),
            "size": resource.get("size").and_then(Value::as_u64).unwrap_or(0),
        }));
    }
    let manifest = listed.iter().find(|f| f["path"] == "SKILL.md")?.clone();
    let name = raw
        .get("frontmatter")
        .and_then(|fm| fm.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let description = raw
        .get("frontmatter")
        .and_then(|fm| fm.get("description"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut hashed: Vec<String> = files
        .iter()
        .filter_map(|r| {
            Some(format!(
                "{} {}",
                r.get("uri").and_then(Value::as_str)?,
                r.get("digest").and_then(Value::as_str)?
            ))
        })
        .collect();
    hashed.sort();
    let mut parts: Vec<String> = vec![server_name.to_string(), uri.to_string()];
    parts.extend(hashed);
    let joined = parts
        .iter()
        .map(|part| format!("{}:{}", part.len(), part))
        .collect::<String>();
    use sha2::Digest as _;
    let version = format!("sha256:{:x}", sha2::Sha256::digest(joined.as_bytes()));
    Some(json!({
        "server": server_name,
        "uri": uri,
        "name": name,
        "description": description,
        "manifest": manifest,
        "files": listed.iter().filter(|f| f["path"] != "SKILL.md").cloned().collect::<Vec<_>>(),
        "version": version,
    }))
}

/// Best-effort `skills/list` → parsed served entries (flag-gated by
/// callers; servers without the extension yield an empty list).
async fn list_served_skills(
    server_name: &str,
    service: &rmcp::service::RunningService<rmcp::service::RoleClient, StarkMcpHandler>,
) -> Vec<Value> {
    let Ok(skills) = retry_mcp_read(|| async {
        service
            .list_all_skills()
            .await
            .map_err(|error| error.to_string())
    })
    .await
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for skill in &skills {
        if let Ok(raw) = serde_json::to_value(skill)
            && let Some(served) = parse_served_skill(server_name, &raw)
        {
            out.push(served);
        }
    }
    out
}

/// `tools/call` with Stark's existing result shaping: text blocks joined as
/// before, `structuredContent` fallback, `isError` gate. The JSON shape is
/// identical to the hand-rolled client's, so truncation and dispatch output
/// do not change.
/// Upstream MCP client `isTransient`: retry HTTP 408/429/5xx (except 501)
/// and connection failures; a JSON-RPC or validation error is not retried.
pub(crate) fn transient_mcp_read_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    for code in ["408", "429", "500", "502", "503", "504"] {
        if lower.contains(&format!("http {code}"))
            || lower.contains(&format!("http/{code}"))
            || lower.contains(&format!("status {code}"))
            || lower.contains(&format!("status: {code}"))
            || lower.contains(&format!("error {code}"))
        {
            return true;
        }
    }
    [
        "timed out",
        "timeout",
        "connection",
        "transport",
        "connection reset",
        "broken pipe",
        "temporarily unavailable",
        "service unavailable",
        "unexpected eof",
        "connection closed",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Retries catalog listings/resource reads after a transient transport
/// failure, two more times 250 ms and 1 s later (upstream `retrying`).
pub(crate) async fn retry_mcp_read<T, F, Fut>(mut call: F) -> Result<T, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    let mut attempt = 0u32;
    loop {
        match call().await {
            Ok(value) => return Ok(value),
            Err(message) if attempt < 2 && transient_mcp_read_error(&message) => {
                tokio::time::sleep(Duration::from_millis(if attempt == 0 {
                    250
                } else {
                    1_000
                }))
                .await;
                attempt += 1;
            }
            Err(message) => return Err(message),
        }
    }
}

async fn call_tool_raw(
    session: &RmcpSession,
    tool: &str,
    args: Value,
    timeout: Duration,
) -> Result<Value, String> {
    let arguments = args.as_object().cloned().unwrap_or_default();
    let params =
        rmcp::model::CallToolRequestParams::new(tool.to_string()).with_arguments(arguments);
    let result = tokio::time::timeout(timeout, session.service.call_tool(params))
        .await
        .map_err(|_| format!("MCP tool {tool} timed out"))?
        .map_err(|error| error.to_string())?;
    serde_json::to_value(&result).map_err(|error| error.to_string())
}

async fn call_tool(
    session: &RmcpSession,
    tool: &str,
    args: Value,
    timeout: Duration,
    media_dir: &Path,
    codemode: bool,
) -> Result<String, String> {
    let value = call_tool_raw(session, tool, args, timeout).await?;
    shape_tool_result(&value, media_dir, codemode)
}

/// DIVERGES FROM vendor/opencode (packages/core/src/tool/mcp.ts):
/// `toContent` shaping adapted to Stark's text tool outcomes —
/// text parts pass through; media-mime blobs are
/// saved to `media_dir` and referenced (upstream sends an inline
/// file part — Stark tool results have no file-part channel, so the
/// saved path is the model-facing equivalent, readable via the read
/// tool); textual blobs decode inline as `[Resource <label>
/// (<mime>)]`; other binaries save with upstream's
/// `[Binary resource ...]` line. Resource links contribute their
/// URI; embedded text resources render `[Resource <uri>]`.
/// Errors use only text parts, like upstream's failure message.
fn shape_tool_result(value: &Value, media_dir: &Path, codemode: bool) -> Result<String, String> {
    let content = value
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if value.get("isError").and_then(Value::as_bool) == Some(true) {
        let text = content
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        // Upstream tool/mcp.ts: structuredContent wins when in Code Mode or
        // when the server sent no text blocks; otherwise the text error wins.
        if let Some(structured) = value
            .get("structuredContent")
            .filter(|value| !value.is_null())
            && (codemode || text.is_empty())
        {
            return Err(structured.to_string());
        }
        return Err(if text.is_empty() {
            "MCP tool returned an error".to_string()
        } else {
            text
        });
    }
    let mut lines: Vec<String> = Vec::new();
    for part in &content {
        match part.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = part.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    lines.push(text.to_string());
                }
            }
            Some("resource_link") => {
                if let Some(uri) = part.get("uri").and_then(Value::as_str) {
                    lines.push(uri.to_string());
                }
            }
            Some("resource") => {
                if let Some(resource) = part.get("resource") {
                    let uri = resource
                        .get("uri")
                        .and_then(Value::as_str)
                        .unwrap_or("content");
                    if let Some(text) = resource.get("text").and_then(Value::as_str) {
                        lines.push(format!("[Resource {uri}]\n{text}"));
                    } else if let Some(blob) = resource.get("blob").and_then(Value::as_str) {
                        let mime = resource
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        lines.push(shape_blob(blob, mime, uri, media_dir));
                    }
                }
            }
            Some("image") | Some("audio") => {
                if let Some(data) = part.get("data").and_then(Value::as_str) {
                    let mime = part
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    lines.push(shape_blob(data, mime, "content", media_dir));
                }
            }
            _ => {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    lines.push(text.to_string());
                }
            }
        }
    }
    let text = lines.join("\n");
    if text.is_empty()
        && let Some(structured) = value.get("structuredContent")
    {
        return Ok(structured.to_string());
    }
    if text.is_empty() {
        Ok(value.to_string())
    } else {
        Ok(text)
    }
}

fn mime_is_textual(essence: &str) -> bool {
    essence.is_empty()
        || essence.starts_with("text/")
        || essence == "application/json"
        || essence.ends_with("+json")
        || essence == "application/xml"
        || essence.ends_with("+xml")
        || essence == "application/javascript"
        || essence == "application/x-javascript"
}

fn mime_extension(essence: &str) -> &'static str {
    match essence {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "application/pdf" => "pdf",
        "audio/mpeg" => "mp3",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/ogg" => "ogg",
        "audio/mp4" => "m4a",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        _ => "bin",
    }
}

fn shape_blob(data: &str, mime: &str, label: &str, media_dir: &Path) -> String {
    use base64::Engine as _;
    let essence = mime_essence(mime);
    let compact: String = data.chars().filter(|c| !c.is_whitespace()).collect();
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&compact) else {
        return format!("[Resource {label} ({mime}) unreadable]");
    };
    if mime_is_textual(&essence) {
        let text = String::from_utf8_lossy(&bytes);
        return format!("[Resource {label} ({mime})]\n{text}");
    }
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(&bytes);
    let ext = mime_extension(&essence);
    let hex: String = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let name = format!("{hex}.{ext}");
    if let Err(error) = std::fs::create_dir_all(media_dir)
        .and_then(|()| std::fs::write(media_dir.join(&name), &bytes))
    {
        return format!("MCP media save failed for {label}: {error}");
    }
    format!(
        "[Binary resource {label} ({mime}, {} bytes) saved to {}]",
        bytes.len(),
        media_dir.join(&name).display()
    )
}

async fn close_session(session: RmcpSession) {
    let _ = session.service.cancel().await;
    // Dropping the service tears down the transport; the stdio child is
    // SIGTERMed before being killed by rmcp's own cleanup.
}

/// Attribute an in-flight call to the elicitation bridge so a server input
/// request is answered in the right chat. Called while holding the session
/// lock; every `call_tool` below is wrapped the same way.
async fn set_bridge(server: &Arc<McpServer>, ctx: &ToolContext, tool: &str) {
    *server.elicit.lock().await = Some(ElicitBridge {
        broker: ctx.questions.clone(),
        chat_id: ctx.chat_id.clone(),
        server: server.name.clone(),
        tool: tool.to_string(),
        interactive: ctx.depth == 0,
    });
}

/// Stored OAuth credentials per server: client id plus the token response.
/// Refresh tokens survive restarts; the browser flow only runs when both the
/// stored set and a refresh are rejected.
#[derive(Serialize, Deserialize)]
struct StoredOAuthCredentials {
    client_id: String,
    token_response: Value,
}

fn oauth_token_path(root: &std::path::Path, server: &str) -> std::path::PathBuf {
    root.join(".deep_agents")
        .join("mcp_oauth")
        .join(format!("{}.json", sanitize(server)))
}

/// True when a call failure means the session lost authorization: 401
/// challenges, scope upgrades, and rejected/failed refreshes. Plain tool
/// errors never match.
fn is_auth_error(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.contains("authorization required")
        || error.contains("insufficient scope")
        || error.contains("refresh token was rejected")
        || error.contains("token refresh failed")
}

/// Minimal percent-decoder for OAuth callback query strings (`%XX` + `+`).
fn url_decode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = &value[index + 1..index + 3];
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    out.push(byte as char);
                    index += 3;
                    continue;
                }
                out.push('%');
                index += 1;
            }
            b'+' => {
                out.push(' ');
                index += 1;
            }
            byte => {
                out.push(byte as char);
                index += 1;
            }
        }
    }
    out
}

struct OAuthCallback {
    code: String,
    state: String,
    iss: Option<String>,
}

/// Paste-code completion input: a full redirect URL (query parsed for
/// code/state/iss) or a bare code (state = the attempt's expected one).
fn parse_pasted_code(raw: &str, expected_state: &str) -> (String, String, Option<String>) {
    let text = raw.trim();
    if let Some((_, query)) = text.split_once('?')
        && text.contains("code=")
    {
        let mut code = String::new();
        let mut state = expected_state.to_string();
        let mut iss = None;
        for pair in query.split('&') {
            if let Some(value) = pair.strip_prefix("code=") {
                code = url_decode(value);
            } else if let Some(value) = pair.strip_prefix("state=") {
                state = url_decode(value);
            } else if let Some(value) = pair.strip_prefix("iss=") {
                iss = Some(url_decode(value));
            }
        }
        return (code, state, iss);
    }
    (text.to_string(), expected_state.to_string(), None)
}

/// Parse `GET /callback?code=..&state=..[&iss=..] HTTP/1.1` request lines.
fn parse_oauth_callback(request_line: &str) -> Option<OAuthCallback> {
    let path = request_line.split_whitespace().nth(1)?;
    let (_, query) = path.split_once('?')?;
    let mut code = None;
    let mut state = None;
    let mut iss = None;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=')?;
        match key {
            "code" => code = Some(url_decode(value)),
            "state" => state = Some(url_decode(value)),
            "iss" => iss = Some(url_decode(value)),
            _ => {}
        }
    }
    Some(OAuthCallback {
        code: code?,
        state: state?,
        iss,
    })
}

/// Bind a loopback listener for the OAuth redirect. The port is chosen by
/// the OS so no fixed callback port is needed; the redirect URI handed to
/// the provider embeds it.
async fn oauth_callback_listener_to(port: u16) -> Result<(u16, tokio::net::TcpListener), String> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|error| format!("MCP OAuth callback listener failed: {error}"))?;
    let bound = listener
        .local_addr()
        .map_err(|error| format!("MCP OAuth callback listener failed: {error}"))?
        .port();
    Ok((bound, listener))
}

async fn oauth_callback_listener() -> Result<(u16, tokio::net::TcpListener), String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|error| format!("MCP OAuth callback listener failed: {error}"))?;
    let port = listener
        .local_addr()
        .map_err(|error| format!("MCP OAuth callback listener failed: {error}"))?
        .port();
    Ok((port, listener))
}

/// Wait for the provider's browser redirect, then answer with a plain page
/// so the user can close the tab.
async fn wait_for_oauth_callback(
    listener: tokio::net::TcpListener,
    timeout: Duration,
) -> Result<OAuthCallback, String> {
    let (mut stream, _) = tokio::time::timeout(timeout, listener.accept())
        .await
        .map_err(|_| "MCP OAuth timed out waiting for the browser callback".to_string())?
        .map_err(|error| format!("MCP OAuth callback accept failed: {error}"))?;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 1024];
    use tokio::io::AsyncReadExt as _;
    loop {
        let read = tokio::time::timeout(Duration::from_secs(30), stream.read(&mut chunk))
            .await
            .map_err(|_| "MCP OAuth timed out reading the browser callback".to_string())?
            .map_err(|error| format!("MCP OAuth callback read failed: {error}"))?;
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..read]);
        if raw.len() > 65536 || raw.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    let head = String::from_utf8_lossy(&raw);
    let request_line = head.lines().next().unwrap_or("");
    let callback = parse_oauth_callback(request_line)
        .ok_or_else(|| "MCP OAuth callback did not carry a code".to_string())?;
    let body = "<html><body><h1>Authorized</h1><p>You can close this tab and return to Stark.</p></body></html>";
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    use tokio::io::AsyncWriteExt as _;
    let _ = stream.write_all(response.as_bytes()).await;
    Ok(callback)
}

/// On Windows, bare command names may resolve to an npm `.cmd` shim rather
/// than an `.exe`; `CreateProcess` only appends `.exe`, so run those through
/// `cmd /C`. Absolute `.exe` paths and extension-qualified commands stay
/// direct.
fn needs_cmd_shim(command: &str) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let lower = command.to_ascii_lowercase();
    if lower.ends_with(".cmd") || lower.ends_with(".bat") {
        return true;
    }
    let path = std::path::Path::new(command);
    path.extension().is_none() && !path.is_absolute()
}

/// Upstream `Command.parseArguments`: whitespace split keeping quoted
/// strings and `[Image N]` placeholders whole; surrounding quotes stripped.
pub fn parse_command_arguments(input: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let rest: String = chars[i..].iter().collect();
        if rest.starts_with("[Image ")
            && let Some(end) = rest.find(']')
        {
            out.push(rest[..=end].to_string());
            i += end + 1;
            continue;
        }
        let c = chars[i];
        if c == '"' || c == '\'' {
            let mut j = i + 1;
            while j < chars.len() && chars[j] != c {
                j += 1;
            }
            if j < chars.len() {
                out.push(chars[i + 1..j].iter().collect());
                i = j + 1;
            } else {
                out.push(chars[i..].iter().collect());
                i = chars.len();
            }
        } else {
            let mut j = i;
            while j < chars.len()
                && !chars[j].is_whitespace()
                && chars[j] != '"'
                && chars[j] != '\''
            {
                j += 1;
            }
            out.push(chars[i..j].iter().collect());
            i = j;
        }
    }
    out
}

/// Global-manager idempotency lookup for the codemode def builder.
pub fn tool_idempotent_global(fq_name: &str) -> bool {
    McpManager::global().is_some_and(|manager| manager.tool_idempotent(fq_name))
}

/// Upstream `promptMessageText`: text parts and embedded text
/// resources contribute; binary resources and media have no text.
fn prompt_message_text(content: &Value) -> String {
    if let Some(text) = content.get("text").and_then(Value::as_str) {
        return text.to_string();
    }
    if let Some(resource) = content.get("resource")
        && let Some(text) = resource.get("text").and_then(Value::as_str)
    {
        return text.to_string();
    }
    String::new()
}

/// Upstream MCP integration id suffix:
/// `"mcp_" + sha1(name + "\0" + url)[:16]` (core/src/mcp/index.ts).
pub fn mcp_integration_id(name: &str, url: &str) -> String {
    use sha1::Digest as _;
    let digest = sha1::Sha1::digest(format!("{name}\u{0}{url}").as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("mcp_{}", &hex[..16])
}

#[derive(Clone, Debug)]
pub enum OAuthAttemptState {
    Pending,
    Complete,
    Failed(String),
    Expired,
}

pub struct OAuthAttempt {
    pub integration_id: String,
    pub expected_state: String,
    pub state: OAuthAttemptState,
    pub created_ms: i64,
    pub expires_ms: i64,
    pub paste: Arc<std::sync::Mutex<Option<String>>>,
    pub notify: Arc<tokio::sync::Notify>,
    pub cancel: Arc<tokio::sync::Notify>,
}

pub struct McpManager {
    root: std::path::PathBuf,
    servers: RwLock<BTreeMap<String, Arc<McpServer>>>,
    /// Credential store attached by the server at startup: OAuth
    /// successes land here as integration credentials.
    store: RwLock<Option<stark_store::ChatStore>>,
    oauth_attempts: std::sync::Mutex<BTreeMap<String, Arc<std::sync::Mutex<OAuthAttempt>>>>,
    /// Client-hosted attach stacks by server name (upstream
    /// `AttachedEntry`): the top entry serves tools; closing it
    /// restores the previous attached entry.
    attached_stacks: RwLock<BTreeMap<String, Vec<Arc<McpServer>>>>,
}

static MANAGER: OnceLock<Arc<McpManager>> = OnceLock::new();

impl McpManager {
    pub fn init(root: impl Into<std::path::PathBuf>) -> Arc<Self> {
        MANAGER
            .get_or_init(|| {
                Arc::new(Self {
                    root: root.into(),
                    servers: RwLock::new(BTreeMap::new()),

                    store: RwLock::new(None),
                    oauth_attempts: std::sync::Mutex::new(BTreeMap::new()),
                    attached_stacks: RwLock::new(BTreeMap::new()),
                })
            })
            .clone()
    }

    pub fn global() -> Option<Arc<Self>> {
        MANAGER.get().cloned()
    }

    fn config_path(&self) -> std::path::PathBuf {
        self.root.join(".deep_agents").join("mcp_servers.json")
    }

    fn load_config(&self) -> McpConfig {
        let mut config: McpConfig = std::fs::read_to_string(self.config_path())
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        // Upstream reads servers from layered config documents
        // (`mcp` key, highest-priority document wins per server);
        // Stark merges the global document layer over its file, both
        // shapes accepted. Project-layer documents are not read
        // (the manager is harness-global — documented divergence).
        let entries = stark_config::document::load_documents(&self.root, None);
        if let Some(mcp) = entries
            .iter()
            .rev()
            .find_map(|entry| entry.value.get("mcp").cloned())
            && let Some(servers) = mcp.as_object()
        {
            for (name, raw) in servers {
                config
                    .servers
                    .insert(name.clone(), server_config_from_value(raw));
            }
        }
        config
    }

    fn save_config(&self, config: &McpConfig) -> Result<(), String> {
        let path = self.config_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let raw = serde_json::to_string_pretty(config).map_err(|error| error.to_string())?;
        std::fs::write(path, raw).map_err(|error| error.to_string())
    }

    pub async fn start_all(self: Arc<Self>) {
        let config = self.load_config();
        {
            let mut servers = match self.servers.write() {
                Ok(servers) => servers,
                Err(_) => return,
            };
            for (name, cfg) in &config.servers {
                servers.insert(
                    name.clone(),
                    Arc::new(McpServer::new(name.clone(), cfg.clone())),
                );
            }
        }
        let servers = self
            .servers
            .read()
            .map(|servers| servers.values().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        prune_retained(&self.root);
        for server in &servers {
            seed_retained(&self.root, server);
        }
        for server in servers {
            let manager = self.clone();
            tokio::spawn(async move {
                manager.connect_server(server).await;
            });
        }
        // Freshness poller: notification-flagged servers refresh promptly;
        // the rest re-list at most once a minute so catalog drift is picked
        // up even on HTTP transports that cannot receive push notifications.
        let poller = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(15)).await;
                poller.poll_refresh().await;
            }
        });
    }

    /// Schedules a background reconnect when the failure backoff has
    /// elapsed and no attempt is in flight (upstream revive-on-call).
    fn maybe_revive(self: &Arc<Self>, server: &Arc<McpServer>) {
        // Receiver is Arc so the spawned reconnect owns the manager.
        if server.status() == "disabled" || server.connecting.load(Ordering::Acquire) {
            return;
        }
        let due = server
            .retry_at
            .try_lock()
            .ok()
            .and_then(|guard| *guard)
            .is_none_or(|retry_at| Instant::now() >= retry_at);
        if !due {
            return;
        }
        let manager = self.clone();
        let server = server.clone();
        tokio::spawn(async move {
            manager.connect_server(server).await;
        });
    }

    async fn connect_server(&self, server: Arc<McpServer>) {
        if server.config.disabled && !server.force_connect.load(Ordering::Acquire) {
            server.set_status("disabled", "");
            return;
        }
        if server.connecting.swap(true, Ordering::AcqRel) {
            return;
        }
        self.connect_server_inner(&server).await;
        server.connecting.store(false, Ordering::Release);
    }

    async fn connect_server_inner(&self, server: &Arc<McpServer>) {
        let server = server.clone();
        let startup = Duration::from_secs_f64(server.config.startup_timeout_sec.max(1.0));
        let result: Result<bool, ConnectError> = tokio::time::timeout(startup, async {
            let session = connect_session(
                &server.config,
                server.list_changed.clone(),
                server.resources_changed.clone(),
                server.prompts_changed.clone(),
                server.elicit.clone(),
            )
            .await?;
            install_session(&server, session, &self.root)
                .await
                .map_err(ConnectError::Failed)
        })
        .await
        .map_err(|_| {
            ConnectError::Failed(format!(
                "MCP server '{}' startup timed out after {startup:?}",
                server.name
            ))
        })
        .and_then(|inner| inner);
        match result {
            Ok(_) => record_connect_success(&server),
            Err(ConnectError::AuthRequired { challenge: _ }) if server.config.oauth_disabled => {
                record_connect_failure(&server, server.retained_seeded.load(Ordering::Acquire));
                // Upstream `oauth: false`: authorization disabled, the
                // 401 surfaces as a plain connection failure.
                server.set_status(
                    "failed",
                    "MCP server requires OAuth authorization (HTTP 401)",
                );
            }
            Err(ConnectError::AuthRequired { challenge }) => {
                record_connect_failure(&server, server.retained_seeded.load(Ordering::Acquire));
                *server.auth_challenge.lock().await = challenge;
                server.set_status(
                    "auth_required",
                    "MCP server requires OAuth authorization; it completes on the next tool call.",
                );
            }
            Err(other) => {
                record_connect_failure(&server, server.retained_seeded.load(Ordering::Acquire));
                server.set_status("failed", &other.message())
            }
        }
    }

    /// Re-list a connected server's tools and update the cache when the set
    /// changed. Returns true when the catalog changed (revision bumped).
    async fn refresh_server(&self, name: &str) -> Result<bool, String> {
        let server = self
            .servers
            .read()
            .ok()
            .and_then(|servers| servers.get(name).cloned())
            .ok_or_else(|| format!("server '{name}' not configured"))?;
        if server.status() != "connected" {
            return Err(format!(
                "MCP server '{name}' is not connected (status: {})",
                server.status()
            ));
        }
        let refresh_catalogs = server.resources_changed.load(Ordering::Acquire)
            || server.prompts_changed.load(Ordering::Acquire);
        let tools = {
            let guard = server.session.lock().await;
            let session = guard
                .as_ref()
                .ok_or_else(|| format!("MCP server '{name}' has no session"))?;
            let tools = list_all_tools(&session.service).await?;
            if refresh_catalogs {
                let (resources, templates, prompts) = list_catalogs(name, &session.service).await;
                if let Ok(mut guard) = server.resources.write() {
                    *guard = resources;
                }
                if let Ok(mut guard) = server.templates.write() {
                    *guard = templates;
                }
                if let Ok(mut guard) = server.prompts.write() {
                    *guard = prompts;
                }
                server.resources_changed.store(false, Ordering::Release);
                server.prompts_changed.store(false, Ordering::Release);
                emit_mcp_bus("mcp.resources.changed", json!({"server": name}));
                emit_mcp_bus("mcp.prompts.changed", json!({"server": name}));
            }
            tools
        };
        let changed = {
            let current = server
                .tools
                .read()
                .map(|tools| tools.clone())
                .unwrap_or_default();
            tool_names_changed(&current, &tools)
        };
        if changed {
            if let Ok(mut current) = server.tools.write() {
                *current = tools.into_iter().take(MAX_TOOLS_PER_SERVER).collect();
            }
            server.bump_revision();
            // Upstream retainedChanged publishes tools + skills together.
            emit_mcp_bus("mcp.tools.changed", json!({"server": name}));
            emit_mcp_bus("mcp.skills.changed", json!({"server": name}));
        }
        {
            let mut last = server.last_refresh.lock().await;
            *last = Instant::now();
        }
        server.needs_refresh.store(false, Ordering::Release);
        Ok(changed)
    }

    async fn poll_refresh(&self) {
        let servers = self
            .servers
            .read()
            .map(|servers| servers.values().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        for server in servers {
            if server.status() != "connected" {
                continue;
            }
            let flagged = server.needs_refresh.load(Ordering::Acquire)
                || server.resources_changed.load(Ordering::Acquire)
                || server.prompts_changed.load(Ordering::Acquire);
            let stale = server.last_refresh.lock().await.elapsed() >= Duration::from_secs(60);
            if (flagged || stale)
                && let Err(error) = self.refresh_server(&server.name).await
            {
                tracing::debug!("[mcp] refresh of '{}' failed: {error}", server.name);
            }
        }
    }

    /// Current catalog revision for a server (0 = never loaded). Used by
    /// diagnostics and tests to observe refreshes; the HTTP API is unchanged.
    pub fn tool_revision(&self, server: &str) -> Option<u64> {
        self.servers.read().ok().and_then(|servers| {
            servers
                .get(server)
                .map(|server| server.revision.load(Ordering::Acquire))
        })
    }

    pub fn tool_specs_for_scope(&self, scope: &str) -> Vec<Value> {
        self.tool_specs_for_scope_filtered(scope, false)
    }

    /// MCP tools exposed through Code Mode (server `codemode` defaults true).
    pub fn codemode_tool_specs_for_scope(&self, scope: &str) -> Vec<Value> {
        self.tool_specs_for_scope_filtered(scope, true)
    }

    /// Server name → instructions text, for Code Mode namespace lines.
    pub fn namespace_descriptions(&self) -> BTreeMap<String, String> {
        let Ok(servers) = self.servers.read() else {
            return BTreeMap::new();
        };
        servers
            .values()
            .filter_map(|server| {
                let text = server.config.instructions.trim();
                (!text.is_empty()).then(|| (server.name.clone(), text.to_string()))
            })
            .collect()
    }

    /// Codemode idempotency from tool annotations (upstream:
    /// `readOnlyHint || idempotentHint` registers idempotent; MCP
    /// defines idempotentHint only for writing tools, a read-only
    /// tool is safe to repeat too).
    pub fn tool_idempotent(&self, fq_name: &str) -> bool {
        let Ok((server_name, tool_name)) = parse_fq(fq_name) else {
            return false;
        };
        let Ok(servers) = self.servers.read() else {
            return false;
        };
        let Some(server) = servers
            .iter()
            .find(|(name, _)| sanitize(name) == server_name)
            .map(|(_, server)| server.clone())
        else {
            return false;
        };
        let Ok(tools) = server.tools.read() else {
            return false;
        };
        let tool_name = resolve_cached_tool(&tools, &tool_name);
        tools.iter().any(|tool| {
            tool.get("name").and_then(Value::as_str) == Some(tool_name.as_str())
                && tool.get("annotations").is_some_and(|annotations| {
                    annotations.get("readOnlyHint").and_then(Value::as_bool) == Some(true)
                        || annotations.get("idempotentHint").and_then(Value::as_bool) == Some(true)
                })
        })
    }

    /// Whether one `mcp__server__tool` name belongs to a Code Mode server.
    pub fn is_codemode_tool(&self, name: &str) -> bool {
        let server_name = name
            .trim_start_matches("mcp__")
            .split("__")
            .next()
            .unwrap_or("");
        if server_name.is_empty() {
            return false;
        }
        self.servers
            .read()
            .ok()
            .and_then(|servers| {
                servers
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(server_name))
                    .map(|(_, server)| server.config.codemode.unwrap_or(true))
            })
            .unwrap_or(false)
    }

    fn tool_specs_for_scope_filtered(&self, scope: &str, codemode_only: bool) -> Vec<Value> {
        let servers = match self.servers.read() {
            Ok(servers) => servers.values().cloned().collect::<Vec<_>>(),
            Err(_) => return Vec::new(),
        };
        let mut specs = Vec::new();
        for server in servers {
            // Retained catalogs serve while starting/failed/auth-required
            // (upstream lifecycle), never while disabled.
            let status = server.status();
            let servable = status == "connected"
                || (status != "disabled" && server.retained_seeded.load(Ordering::Acquire));
            if !servable || !scope_matches(&server.config.scopes, scope) {
                continue;
            }
            if codemode_only && !server.config.codemode.unwrap_or(true) {
                continue;
            }
            let enabled: Vec<&str> = server
                .config
                .enabled_tools
                .iter()
                .map(String::as_str)
                .collect();
            let disabled: Vec<&str> = server
                .config
                .disabled_tools
                .iter()
                .map(String::as_str)
                .collect();
            let tools = match server.tools.read() {
                Ok(tools) => tools.clone(),
                Err(_) => continue,
            };
            for tool in tools {
                let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
                if name.is_empty()
                    || (!enabled.is_empty() && !enabled.contains(&name))
                    || disabled.contains(&name)
                {
                    continue;
                }
                // MCP Apps: tools the server shows only to its app
                // are never offered to the model.
                if stark_config::flags::enabled("mcp_apps")
                    && !app_view(&tool).1.iter().any(|v| v == "model")
                {
                    continue;
                }
                specs.push(tool_spec(&server.name, name, &tool));
            }
        }
        // Codex parity (PR #2611 class): MCP tools must surface in a stable
        // order. Discovery order can shift mid-conversation via
        // notifications/tools/list_changed, and any order change busts the
        // provider prompt cache for the rest of a long turn sequence.
        specs.sort_by(|left, right| {
            let left_name = left
                .get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let right_name = right
                .get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            left_name.cmp(right_name)
        });
        specs
    }

    /// Rank MCP specs for `tool_search`. Pure matching so it can be tested
    /// without a live server.
    pub fn search(&self, scope: &str, query: &str, limit: usize) -> Vec<Value> {
        rank_tools(&self.tool_specs_for_scope(scope), query, limit)
    }

    pub fn status_snapshot(&self) -> Vec<Value> {
        let servers = match self.servers.read() {
            Ok(servers) => servers.values().cloned().collect::<Vec<_>>(),
            Err(_) => return Vec::new(),
        };
        servers
            .iter()
            .map(|server| {
                json!({
                    "name": server.name,
                    "title": server
                        .server_title
                        .read()
                        .ok()
                        .map(|guard| guard.clone())
                        .filter(|title| !title.is_empty())
                        .unwrap_or_else(|| server.name.clone()),
                    "status": server.status(),
                    "transport": if server.config.url.is_empty() { "stdio" } else { "http" },
                    "error": server.error.read().map(|value| value.clone()).unwrap_or_default(),
                    "tool_count": server.tool_count(),
                    "scopes": server.config.scopes,
                    "instructions": server.config.instructions,
                })
            })
            .collect()
    }

    /// Whether `name` is a known server (live runtime entry or
    /// present in the persisted/merged config). The upstream
    /// remove/connect/disconnect routes 404 unknown servers, while
    /// `remove_server` itself is idempotent — callers check first.
    pub fn has_server(&self, name: &str) -> bool {
        let live = self
            .servers
            .read()
            .map(|servers| servers.contains_key(name))
            .unwrap_or(false);
        live || self.load_config().servers.contains_key(name)
    }

    /// Remote servers that register as OAuth integrations (upstream
    /// `register()`): `(name, url)` pairs, skipping `oauth: false`
    /// and identity servers (Stark identities are not implemented;
    /// upstream registers oidc identities via shared sign-in only).
    pub fn integration_servers(&self) -> Vec<(String, String)> {
        let Ok(servers) = self.servers.read() else {
            return Vec::new();
        };
        servers
            .values()
            .filter(|server| {
                !server.config.url.trim().is_empty()
                    && !server.config.oauth_disabled
                    && server.config.identity.is_none()
            })
            .map(|server| (server.name.clone(), server.config.url.clone()))
            .collect()
    }

    /// Full resource catalog across connected servers (upstream
    /// `mcp.resourceCatalog`): `{resources, templates}` with the
    /// upstream schema fields.
    pub fn resource_catalog(&self) -> Value {
        let servers = match self.servers.read() {
            Ok(servers) => servers.values().cloned().collect::<Vec<_>>(),
            Err(_) => return json!({"resources": [], "templates": []}),
        };
        let mut resources = Vec::new();
        let mut templates = Vec::new();
        for server in &servers {
            if server.status() != "connected" {
                continue;
            }
            if let Ok(guard) = server.resources.read() {
                resources.extend(guard.iter().cloned());
            }
            if let Ok(guard) = server.templates.read() {
                templates.extend(guard.iter().cloned());
            }
        }
        json!({"resources": resources, "templates": templates})
    }

    /// One connected server's catalog (upstream `mcp.resources`).
    pub fn resources_for_server(&self, name: &str) -> Option<Value> {
        let server = self.servers.read().ok()?.get(name).cloned()?;
        Some(json!({
            "resources": server.resources.read().map(|g| g.clone()).unwrap_or_default(),
            "templates": server.templates.read().map(|g| g.clone()).unwrap_or_default(),
        }))
    }

    /// Negotiated initialize instructions per server (live).
    pub fn live_instructions(&self) -> BTreeMap<String, String> {
        let Ok(servers) = self.servers.read() else {
            return BTreeMap::new();
        };
        servers
            .iter()
            .filter_map(|(name, server)| {
                server
                    .server_instructions
                    .read()
                    .ok()
                    .map(|guard| guard.clone())
                    .filter(|text| !text.trim().is_empty())
                    .map(|text| (name.clone(), text))
            })
            .collect()
    }

    /// All cached prompt definitions across connected servers.
    pub fn prompt_definitions(&self) -> Vec<Value> {
        let servers = match self.servers.read() {
            Ok(servers) => servers.values().cloned().collect::<Vec<_>>(),
            Err(_) => return Vec::new(),
        };
        let mut prompts = Vec::new();
        for server in &servers {
            if server.status() != "connected" {
                continue;
            }
            if let Ok(guard) = server.prompts.read() {
                prompts.extend(guard.iter().cloned());
            }
        }
        prompts
    }

    /// All served MCP skills across connected servers.
    pub fn mcp_skills(&self) -> Vec<Value> {
        let servers = match self.servers.read() {
            Ok(servers) => servers.values().cloned().collect::<Vec<_>>(),
            Err(_) => return Vec::new(),
        };
        let mut out = Vec::new();
        for server in &servers {
            if server.status() != "connected" {
                continue;
            }
            if let Ok(guard) = server.skills.read() {
                out.extend(guard.iter().cloned());
            }
        }
        out
    }

    /// Reads one served skill file through `resources/read`, verifying
    /// size and sha256 digest against the listed entry (upstream
    /// `readSkill` checks). Returns the decoded bytes.
    pub async fn read_skill_file(
        &self,
        served: &Value,
        file_path: &str,
        ctx: &ToolContext,
    ) -> Result<Vec<u8>, String> {
        let server_name = served
            .get("server")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let server = self.server_for(&server_name)?;
        if server.status() != "connected" {
            return Err(format!(
                "MCP server '{server_name}' is not connected (status: {})",
                server.status()
            ));
        }
        if !scope_matches(&server.config.scopes, &ctx.scope) {
            return Err(format!(
                "MCP skill '{server_name}' is not exposed to scope '{}'",
                ctx.scope
            ));
        }
        let entry = if file_path == "SKILL.md" {
            served.get("manifest").cloned()
        } else {
            served
                .get("files")
                .and_then(Value::as_array)
                .and_then(|files| {
                    files
                        .iter()
                        .find(|f| f.get("path").and_then(Value::as_str) == Some(file_path))
                        .cloned()
                })
        }
        .ok_or_else(|| format!("skill file '{file_path}' is not listed by '{server_name}'"))?;
        let uri = entry
            .get("uri")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let content = self.read_resource(&server_name, &uri, ctx).await?;
        use base64::Engine as _;
        let mut bytes: Vec<u8> = Vec::new();
        for part in content
            .get("contents")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                bytes.extend_from_slice(text.as_bytes());
            } else if let Some(blob) = part.get("blob").and_then(Value::as_str) {
                let compact: String = blob.chars().filter(|c| !c.is_whitespace()).collect();
                bytes.extend(
                    base64::engine::general_purpose::STANDARD
                        .decode(&compact)
                        .map_err(|error| error.to_string())?,
                );
            }
        }
        // Verify against the listed digest/size (size first, like rmcp).
        let expected_size = entry.get("size").and_then(Value::as_u64).unwrap_or(0);
        if bytes.len() as u64 != expected_size {
            return Err(format!(
                "skill file {uri} is {} bytes, the manifest says {expected_size}",
                bytes.len()
            ));
        }
        let digest = entry
            .get("digest")
            .and_then(Value::as_str)
            .unwrap_or_default();
        use sha2::Digest as _;
        let actual = format!("sha256:{:x}", sha2::Sha256::digest(&bytes));
        if actual != digest {
            return Err(format!(
                "skill file {uri} has digest {actual}, the manifest says {digest}"
            ));
        }
        Ok(bytes)
    }

    /// Confirms a skill by its SKILL.md URI via `skills/get`
    /// (upstream resolver for `<server>:<uri>` addresses) and caches
    /// the served entry on the server.
    pub async fn confirm_skill(
        &self,
        server_name: &str,
        uri: &str,
        ctx: &ToolContext,
    ) -> Result<Value, String> {
        let server = self.server_for(server_name)?;
        if server.status() != "connected" {
            return Err(format!(
                "MCP server '{server_name}' is not connected (status: {})",
                server.status()
            ));
        }
        if !scope_matches(&server.config.scopes, &ctx.scope) {
            return Err(format!(
                "MCP skill '{server_name}' is not exposed to scope '{}'",
                ctx.scope
            ));
        }
        let timeout = Duration::from_secs_f64(server.config.tool_timeout_sec.max(1.0));
        let guard = server.session.lock().await;
        let session = guard
            .as_ref()
            .ok_or_else(|| format!("MCP server '{server_name}' has no session"))?;
        set_bridge(&server, ctx, &format!("get_skill:{uri}")).await;
        let params = rmcp::model::GetSkillRequestParams::new(uri.to_string());
        let result = tokio::time::timeout(timeout, session.service.get_skill(params))
            .await
            .map_err(|_| format!("MCP get_skill {server_name}:{uri} timed out"))?
            .map_err(|error| error.to_string());
        server.clear_bridge().await;
        let result = result?;
        let raw = serde_json::to_value(&result.skill).map_err(|error| error.to_string())?;
        let served = parse_served_skill(server_name, &raw)
            .ok_or_else(|| format!("MCP server '{server_name}' did not confirm skill '{uri}'"))?;
        if let Ok(mut skills) = server.skills.write()
            && !skills
                .iter()
                .any(|s| s.get("uri").and_then(Value::as_str) == Some(uri))
        {
            skills.push(served.clone());
        }
        Ok(served)
    }

    /// Raw tool definition for an MCP App call lookup (upstream
    /// `appCall` resolves the tool in the server registry).
    pub fn app_callable_tool(&self, server_name: &str, tool_name: &str) -> Option<Value> {
        let server = self.server_for(server_name).ok()?;
        let tools = server.tools.read().ok()?;
        let actual = resolve_cached_tool(&tools, tool_name);
        tools
            .iter()
            .find(|tool| tool.get("name").and_then(Value::as_str) == Some(actual.as_str()))
            .cloned()
    }

    /// Calls a tool for an MCP App's view (upstream `appCall`):
    /// returns the raw result value shaped as `AppCallResult`
    /// fields by the caller. The caller owns permission approval.
    pub async fn call_for_app(
        &self,
        server_name: &str,
        tool_name: &str,
        args: Value,
        ctx: &ToolContext,
    ) -> Result<Value, String> {
        let server = self.server_for(server_name)?;
        if server.status() != "connected" {
            return Err(format!(
                "MCP server '{server_name}' is not connected (status: {})",
                server.status()
            ));
        }
        if !scope_matches(&server.config.scopes, &ctx.scope) {
            return Err(format!(
                "MCP tool '{server_name}/{tool_name}' is not exposed to scope '{}'",
                ctx.scope
            ));
        }
        let actual = {
            let tools = server
                .tools
                .read()
                .map(|guard| guard.clone())
                .unwrap_or_default();
            resolve_cached_tool(&tools, tool_name)
        };
        let timeout = Duration::from_secs_f64(server.config.tool_timeout_sec.max(1.0));
        let guard = server.session.lock().await;
        let session = guard
            .as_ref()
            .ok_or_else(|| format!("MCP server '{server_name}' has no session"))?;
        set_bridge(&server, ctx, &actual).await;
        let result = call_tool_raw(session, &actual, args, timeout).await;
        server.clear_bridge().await;
        result
    }

    /// Runs `f` under the server's session lock (MCP Events calls
    /// serialize with tool calls like upstream's per-server lock).
    pub(crate) async fn with_session<F, T>(&self, name: &str, f: F) -> Result<T, String>
    where
        F: AsyncFnOnce(&RmcpSession) -> Result<T, String>,
    {
        let server = self.server_for(name)?;
        let guard = server.session.lock().await;
        let session = guard
            .as_ref()
            .ok_or_else(|| format!("MCP server '{name}' is not connected"))?;
        f(session).await
    }

    /// Whether the server declared the events extension at connect
    /// time (upstream `getServerCapabilities()?.extensions?.[EVENTS]`).
    pub fn server_declares_events(&self, name: &str) -> bool {
        let Ok(server) = self.server_for(name) else {
            return false;
        };
        let Ok(guard) = server.session.try_lock() else {
            return false;
        };
        let Some(session) = guard.as_ref() else {
            return false;
        };
        session
            .service
            .peer_info()
            .and_then(|info| info.capabilities.extensions.clone())
            .is_some_and(|extensions| extensions.contains_key(crate::mcp::EVENTS_EXTENSION_ID))
    }

    /// Whether the server currently holds a live session (any
    /// capability set) — distinguishes "disconnected, keep waiting"
    /// from "connected without events" for follow loops.
    pub fn has_session(&self, name: &str) -> bool {
        let Ok(server) = self.server_for(name) else {
            return false;
        };
        let Ok(guard) = server.session.try_lock() else {
            return false;
        };
        guard.is_some()
    }

    fn server_for(&self, name: &str) -> Result<Arc<McpServer>, String> {
        self.servers
            .read()
            .ok()
            .and_then(|servers| servers.get(name).cloned())
            .ok_or_else(|| format!("unknown MCP server '{name}'"))
    }

    /// `resources/read` shaped as upstream `Mcp.ResourceContent`
    /// (`_meta` stripped: it is for MCP App hosts, not the model).
    pub async fn read_resource(
        &self,
        server_name: &str,
        uri: &str,
        ctx: &ToolContext,
    ) -> Result<Value, String> {
        let server = self.server_for(server_name)?;
        if server.status() != "connected" {
            return Err(format!(
                "MCP server '{server_name}' is not connected or does not expose resources"
            ));
        }
        if !scope_matches(&server.config.scopes, &ctx.scope) {
            return Err(format!(
                "MCP resource '{server_name}:{uri}' is not exposed to scope '{}'",
                ctx.scope
            ));
        }
        let timeout = Duration::from_secs_f64(server.config.tool_timeout_sec.max(1.0));
        let guard = server.session.lock().await;
        let session = guard
            .as_ref()
            .ok_or_else(|| format!("MCP server '{server_name}' has no session"))?;
        set_bridge(&server, ctx, &format!("read_resource:{uri}")).await;
        // Upstream `read` wrapper retries transient transport failures two
        // more times (250 ms then 1 s) before giving up.
        let mut attempt = 0u32;
        let result = loop {
            let params = rmcp::model::ReadResourceRequestParams::new(uri.to_string());
            match tokio::time::timeout(timeout, session.service.read_resource(params)).await {
                Ok(Ok(result)) => break Ok(result),
                Ok(Err(error)) => {
                    let message = error.to_string();
                    if attempt < 2 && transient_mcp_read_error(&message) {
                        tokio::time::sleep(Duration::from_millis(if attempt == 0 {
                            250
                        } else {
                            1_000
                        }))
                        .await;
                        attempt += 1;
                        continue;
                    }
                    break Err(message);
                }
                Err(_) => {
                    break Err(format!("MCP resource {server_name}:{uri} timed out"));
                }
            }
        };
        server.clear_bridge().await;
        let result = result?;
        let mut contents = Vec::new();
        for part in &result.contents {
            let raw = serde_json::to_value(part).map_err(|error| error.to_string())?;
            let part_uri = raw
                .get("uri")
                .and_then(Value::as_str)
                .unwrap_or(uri)
                .to_string();
            let mime = raw
                .get("mimeType")
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some(text) = raw.get("text").and_then(Value::as_str) {
                let mut entry = json!({"type": "text", "uri": part_uri, "text": text});
                if let Some(mime) = mime {
                    entry["mimeType"] = json!(mime);
                }
                contents.push(entry);
            } else if let Some(blob) = raw.get("blob").and_then(Value::as_str) {
                let mut entry = json!({"type": "blob", "uri": part_uri, "blob": blob});
                if let Some(mime) = mime {
                    entry["mimeType"] = json!(mime);
                }
                contents.push(entry);
            }
        }
        Ok(json!({"server": server_name, "uri": uri, "contents": contents}))
    }

    /// `prompts/get` rendered to prompt text (upstream command plugin):
    /// text parts and embedded text resources joined with `\n`, trimmed.
    pub async fn get_prompt_text(
        &self,
        server_name: &str,
        prompt_name: &str,
        arguments: &BTreeMap<String, String>,
        ctx: &ToolContext,
    ) -> Result<String, String> {
        let server = self.server_for(server_name)?;
        if server.status() != "connected" {
            return Err(format!("MCP prompt not found: {server_name}:{prompt_name}"));
        }
        if !scope_matches(&server.config.scopes, &ctx.scope) {
            return Err(format!(
                "MCP prompt '{server_name}:{prompt_name}' is not exposed to scope '{}'",
                ctx.scope
            ));
        }
        let timeout = Duration::from_secs_f64(server.config.tool_timeout_sec.max(1.0));
        let guard = server.session.lock().await;
        let session = guard
            .as_ref()
            .ok_or_else(|| format!("MCP server '{server_name}' has no session"))?;
        set_bridge(&server, ctx, &format!("prompt:{prompt_name}")).await;
        let json_args: serde_json::Map<String, Value> = arguments
            .iter()
            .map(|(key, value)| (key.clone(), Value::String(value.clone())))
            .collect();
        let params = rmcp::model::GetPromptRequestParams::new(prompt_name.to_string())
            .with_arguments(json_args);
        let result = tokio::time::timeout(timeout, session.service.get_prompt(params))
            .await
            .map_err(|_| format!("MCP prompt {server_name}:{prompt_name} timed out"))?
            .map_err(|error| format!("MCP prompt {server_name}:{prompt_name} failed: {error}"));
        server.clear_bridge().await;
        let result = result?;
        let raw = serde_json::to_value(&result).map_err(|error| error.to_string())?;
        let mut parts: Vec<String> = Vec::new();
        if let Some(messages) = raw.get("messages").and_then(Value::as_array) {
            for message in messages {
                if let Some(content) = message.get("content") {
                    parts.push(prompt_message_text(content));
                }
            }
        }
        Ok(parts.join("\n").trim().to_string())
    }

    pub async fn call(
        self: &Arc<Self>,
        fq_name: &str,
        args: Value,
        ctx: &ToolContext,
    ) -> Result<String, String> {
        let (server_name, tool_name) = parse_fq(fq_name)?;
        let server = self
            .servers
            .read()
            .ok()
            .and_then(|servers| servers.get(&server_name).cloned())
            .ok_or_else(|| format!("unknown MCP server '{server_name}'"))?;
        if server.status() == "auth_required" {
            self.authorize_interactive(&server, ctx).await?;
        }
        if server.status() != "connected" {
            // Revive-on-call (upstream resilience): a failed server
            // reconnects in the background once its backoff elapses;
            // this call still fails fast with the retained-catalog
            // error shape.
            self.maybe_revive(&server);
            return Err(format!(
                "MCP server '{server_name}' is not connected (status: {})",
                server.status()
            ));
        }
        if !scope_matches(&server.config.scopes, &ctx.scope) {
            return Err(format!(
                "MCP tool '{fq_name}' is not exposed to scope '{}'",
                ctx.scope
            ));
        }
        let actual_tool = server
            .tools
            .read()
            .ok()
            .map(|tools| resolve_cached_tool(&tools, &tool_name))
            .unwrap_or_else(|| tool_name.clone());
        if server.config.approval == "prompt" {
            if stark_sandbox::SandboxProfile::from_env(&ctx.workspace).approval
                == stark_sandbox::ApprovalPolicy::Never
            {
                return Err(format!(
                    "MCP tool call {server_name}/{actual_tool} requires approval, but approval policy is 'never'"
                ));
            }
            if ctx.depth > 0 {
                return Err(format!(
                    "MCP tool call {server_name}/{actual_tool} requires approval; subagents run non-interactively"
                ));
            }
            let question = json!({
                "id": "mcp-approval",
                "question": format!("Approve MCP tool call {server_name}/{actual_tool} with {}?", truncate(&args.to_string(), 400)),
                "options": ["Approve", "Deny"],
            });
            let answers = ctx
                .questions
                .ask(&ctx.chat_id, vec![question], 180)
                .await
                .map_err(|error| error.to_string())?;
            let approved = answers.iter().any(|answer| {
                answer
                    .get("selected")
                    .and_then(Value::as_array)
                    .is_some_and(|selected| {
                        selected.iter().any(|item| {
                            item.as_str()
                                .is_some_and(|value| value.eq_ignore_ascii_case("approve"))
                        })
                    })
            });
            if !approved {
                return Err(format!(
                    "MCP tool call {server_name}/{actual_tool} was not approved"
                ));
            }
        }
        let timeout = Duration::from_secs_f64(server.config.tool_timeout_sec.max(1.0));
        let media_dir = ctx.harness_root.join(".deep_agents").join("mcp-media");
        let (first, saw_change) = {
            let guard = server.session.lock().await;
            let session = guard
                .as_ref()
                .ok_or_else(|| format!("MCP server '{server_name}' has no session"))?;
            set_bridge(&server, ctx, &actual_tool).await;
            let result = call_tool(
                session,
                &actual_tool,
                args.clone(),
                timeout,
                &media_dir,
                ctx.in_program,
            )
            .await;
            server.clear_bridge().await;
            let saw_change = server.take_changed();
            (result, saw_change)
        };
        if saw_change {
            server.mark_refresh_needed();
            // Refresh promptly so the next provider request advertises the
            // new catalog instead of waiting for the background poll.
            if let Err(error) = self.refresh_server(&server_name).await {
                tracing::debug!("[mcp] refresh after list-changed failed: {error}");
            }
        }
        let error = match first {
            Ok(text) => return Ok(text),
            Err(error) => error,
        };
        // A session that lost authorization mid-life is re-authorized in
        // place (user context is available here) and the call retried once.
        if is_auth_error(&error) {
            self.authorize_interactive(&server, ctx).await?;
            let guard = server.session.lock().await;
            let session = guard.as_ref().ok_or_else(|| {
                format!("MCP server '{server_name}' has no session after authorization")
            })?;
            set_bridge(&server, ctx, &actual_tool).await;
            let retry = call_tool(
                session,
                &actual_tool,
                args,
                timeout,
                &media_dir,
                ctx.in_program,
            )
            .await;
            server.clear_bridge().await;
            return retry;
        }
        // A stale catalog surfaces as "unknown tool": refresh once,
        // re-resolve the name against the new cache, and retry once before
        // giving up. This covers tools added or renamed mid-run.
        if is_unknown_tool_error(&error) && self.refresh_server(&server_name).await.is_ok() {
            let retry_tool = server
                .tools
                .read()
                .ok()
                .map(|tools| resolve_cached_tool(&tools, &tool_name))
                .unwrap_or_else(|| actual_tool.clone());
            let retry = {
                let guard = server.session.lock().await;
                let session = guard.as_ref().ok_or_else(|| {
                    format!("MCP server '{server_name}' has no session after refresh")
                })?;
                set_bridge(&server, ctx, &retry_tool).await;
                let out = call_tool(
                    session,
                    &retry_tool,
                    args,
                    timeout,
                    &media_dir,
                    ctx.in_program,
                )
                .await;
                server.clear_bridge().await;
                out
            };
            return retry;
        }
        // A dead stdio pipe or a hung HTTP transport is recovered by one
        // restart + retry; a normal tool error is returned unchanged.
        if !transport_failure(&error) {
            return Err(error);
        }
        self.restart_server(&server_name).await?;
        let server = self
            .servers
            .read()
            .ok()
            .and_then(|servers| servers.get(&server_name).cloned())
            .ok_or_else(|| format!("MCP server '{server_name}' disappeared during restart"))?;
        let guard = server.session.lock().await;
        let session = guard
            .as_ref()
            .ok_or_else(|| format!("MCP server '{server_name}' has no session after restart"))?;
        set_bridge(&server, ctx, &actual_tool).await;
        let out = call_tool(
            session,
            &actual_tool,
            args,
            timeout,
            &media_dir,
            ctx.in_program,
        )
        .await;
        server.clear_bridge().await;
        out
    }

    /// Install an already-authorized rmcp transport (OAuth): serve, list,
    /// and adopt the session through the standard install path.
    async fn install_authorized(
        &self,
        server: &Arc<McpServer>,
        transport: rmcp::transport::StreamableHttpClientTransport<
            rmcp::transport::auth::AuthClient<reqwest013::Client>,
        >,
    ) -> Result<(), String> {
        use rmcp::ServiceExt as _;
        let handler = StarkMcpHandler {
            changed: server.list_changed.clone(),
            resources_changed: server.resources_changed.clone(),
            prompts_changed: server.prompts_changed.clone(),
            elicit: server.elicit.clone(),
        };
        let service = handler
            .serve(transport)
            .await
            .map_err(|error| format!("MCP OAuth session failed for '{}': {error}", server.name))?;
        install_session(server, RmcpSession { service }, &self.root)
            .await
            .map(|_| ())
    }

    /// Attaches the credential store (server startup): OAuth successes
    /// persist integration credentials alongside the legacy token file.
    pub fn attach_store(&self, store: stark_store::ChatStore) {
        if let Ok(mut guard) = self.store.write() {
            *guard = Some(store);
        }
    }

    fn attached_store(&self) -> Option<stark_store::ChatStore> {
        self.store.read().ok().and_then(|guard| guard.clone())
    }

    /// Active OAuth credential for this server from the store, as
    /// `(client_id, token response)` for silent restore.
    async fn stored_oauth_from_store(
        &self,
        server: &Arc<McpServer>,
    ) -> Option<(String, rmcp::transport::auth::OAuthTokenResponse)> {
        let store = self.attached_store()?;
        let integration_id = mcp_integration_id(&server.name, &server.config.url);
        let record = store
            .credential_active(&integration_id)
            .await
            .ok()
            .flatten()?;
        if record.value.get("type").and_then(Value::as_str) != Some("oauth") {
            return None;
        }
        let access = record.value.get("access").and_then(Value::as_str)?;
        let refresh = record
            .value
            .get("refresh")
            .and_then(Value::as_str)
            .unwrap_or("");
        let expires_ms = record
            .value
            .get("expires")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let remaining_secs = ((expires_ms - chrono::Utc::now().timestamp_millis()) / 1000).max(0);
        let client_id = record
            .value
            .pointer("/metadata/clientId")
            .and_then(Value::as_str)
            .unwrap_or("stark-rs")
            .to_string();
        let token_response: rmcp::transport::auth::OAuthTokenResponse =
            serde_json::from_value(json!({
                "access_token": access,
                "refresh_token": refresh,
                "expires_in": remaining_secs,
                "token_type": "Bearer",
            }))
            .ok()?;
        Some((client_id, token_response))
    }

    /// Persists OAuth tokens after a successful flow: legacy token
    /// file (silent restore across formats) plus an active store
    /// credential for the server's MCP integration.
    async fn persist_oauth_credentials(
        &self,
        server: &Arc<McpServer>,
        client_id: &str,
        token: &rmcp::transport::auth::OAuthTokenResponse,
    ) {
        let stored = StoredOAuthCredentials {
            client_id: client_id.to_string(),
            token_response: serde_json::to_value(token).unwrap_or(Value::Null),
        };
        let path = oauth_token_path(&self.root, &server.name);
        if let Some(parent) = path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        if let Ok(raw) = serde_json::to_string_pretty(&stored) {
            let _ = tokio::fs::write(&path, raw).await;
        }
        if let Some(store) = self.attached_store() {
            let integration_id = mcp_integration_id(&server.name, &server.config.url);
            let token_json = serde_json::to_value(token).unwrap_or(Value::Null);
            let expires_ms = token_json
                .get("expires_in")
                .and_then(Value::as_i64)
                .map(|secs| chrono::Utc::now().timestamp_millis() + secs * 1000)
                .unwrap_or(0);
            let value = json!({
                "type": "oauth",
                "methodID": integration_id,
                "refresh": token_json.get("refresh_token").and_then(Value::as_str).unwrap_or_default(),
                "access": token_json.get("access_token").and_then(Value::as_str).unwrap_or_default(),
                "expires": expires_ms,
                "metadata": {"server": server.name, "clientId": client_id},
            });
            let id = match store.credential_active(&integration_id).await {
                Ok(Some(record)) => record.id,
                _ => {
                    let now = chrono::Utc::now().timestamp_millis();
                    let rand: u64 = uuid::Uuid::new_v4().as_u128() as u64;
                    format!("cred_{now:x}{rand:06x}")
                }
            };
            let _ = store
                .credential_create(&id, &integration_id, &server.name, &value, true)
                .await;
        }
    }

    /// Builds the redirect listener honoring configured
    /// `oauth.callback_port` / `oauth.redirect_uri` when present.
    async fn oauth_listener_for(
        &self,
        server: &Arc<McpServer>,
    ) -> Result<(String, tokio::net::TcpListener), String> {
        let config = server.config.oauth.clone();
        if let Some(uri) = config
            .as_ref()
            .and_then(|c| c.redirect_uri.clone())
            .filter(|u| !u.is_empty())
        {
            let port = uri
                .split("://")
                .nth(1)
                .and_then(|rest| rest.split('/').next())
                .and_then(|host| host.rsplit(':').next())
                .and_then(|port| port.parse::<u16>().ok())
                .unwrap_or(0);
            let (_, listener) = oauth_callback_listener_to(port).await?;
            return Ok((uri, listener));
        }
        if let Some(port) = config.and_then(|c| c.callback_port) {
            let (_, listener) = oauth_callback_listener_to(port).await?;
            return Ok((format!("http://127.0.0.1:{port}/callback"), listener));
        }
        let (port, listener) = oauth_callback_listener().await?;
        Ok((format!("http://127.0.0.1:{port}/callback"), listener))
    }

    /// Starts an authorization round (discovery + PKCE + URL),
    /// honoring configured client_id/secret/scopes.
    async fn begin_oauth(
        &self,
        server: &Arc<McpServer>,
    ) -> Result<
        (
            rmcp::transport::auth::OAuthState,
            tokio::net::TcpListener,
            String,
        ),
        String,
    > {
        let challenge = server.auth_challenge.lock().await.clone();
        let (redirect_uri, listener) = self.oauth_listener_for(server).await?;
        let mut oauth = rmcp::transport::auth::OAuthState::new(&server.config.url, None)
            .await
            .map_err(|error| {
                format!("MCP OAuth discovery failed for '{}': {error}", server.name)
            })?;
        let mut request = rmcp::transport::auth::AuthorizationRequest::new(redirect_uri)
            .with_client_name("stark-rs");
        if let Some(challenge) = challenge.as_deref() {
            request = request.with_challenge(challenge);
        }
        if let Some(config) = &server.config.oauth {
            if let Some(client_id) = &config.client_id {
                request = request.with_preregistered_client(client_id.clone());
                if let Some(secret) = &config.client_secret {
                    request = request.with_client_secret(secret.clone());
                }
            }
            if let Some(scope) = &config.scope {
                let scopes: Vec<&str> = scope.split_whitespace().collect();
                if !scopes.is_empty() {
                    request = request.with_scopes(scopes);
                }
            }
        }
        oauth
            .start_authorization(request)
            .await
            .map_err(|error| format!("MCP OAuth start failed for '{}': {error}", server.name))?;
        let url = oauth
            .get_authorization_url()
            .await
            .map_err(|error| format!("MCP OAuth URL failed for '{}': {error}", server.name))?;
        Ok((oauth, listener, url))
    }

    async fn install_with_credentials(
        &self,
        server: &Arc<McpServer>,
        client_id: &str,
        token_response: rmcp::transport::auth::OAuthTokenResponse,
    ) -> Result<(), String> {
        let mut oauth = rmcp::transport::auth::OAuthState::new(&server.config.url, None)
            .await
            .map_err(|error| format!("MCP OAuth discovery failed: {error}"))?;
        oauth
            .set_credentials(client_id, token_response)
            .await
            .map_err(|error| format!("stored MCP OAuth rejected: {error}"))?;
        let manager = oauth
            .into_authorization_manager()
            .ok_or_else(|| "stored MCP OAuth credentials were rejected".to_string())?;
        let auth_client =
            rmcp::transport::auth::AuthClient::new(reqwest013::Client::default(), manager);
        let transport = rmcp::transport::StreamableHttpClientTransport::with_client(
            auth_client,
            rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(
                server.config.url.clone(),
            ),
        );
        self.install_authorized(server, transport).await
    }

    /// Silent restore: trade stored refresh credentials for a live session.
    /// Fails (→ browser flow) when nothing is stored, the file is corrupt,
    /// or the provider rejected the refresh token.
    async fn authorize_with_stored(&self, server: &Arc<McpServer>) -> Result<(), String> {
        if let Some((client_id, token_response)) = self.stored_oauth_from_store(server).await {
            return self
                .install_with_credentials(server, &client_id, token_response)
                .await;
        }
        let raw = tokio::fs::read_to_string(oauth_token_path(&self.root, &server.name))
            .await
            .map_err(|error| format!("no stored MCP OAuth credentials: {error}"))?;
        let stored: StoredOAuthCredentials =
            serde_json::from_str(&raw).map_err(|error| format!("bad stored MCP OAuth: {error}"))?;
        let token_response: rmcp::transport::auth::OAuthTokenResponse =
            serde_json::from_value(stored.token_response)
                .map_err(|error| format!("bad stored MCP OAuth token: {error}"))?;
        self.install_with_credentials(server, &stored.client_id, token_response)
            .await
    }

    /// Full OAuth login for an `auth_required` server: silent restore first,
    /// otherwise a browser flow (localhost callback, question-broker approval)
    /// whose tokens are persisted for the next restart.
    async fn authorize_interactive(
        &self,
        server: &Arc<McpServer>,
        ctx: &ToolContext,
    ) -> Result<(), String> {
        if self.authorize_with_stored(server).await.is_ok() {
            return Ok(());
        }
        let (mut oauth, listener, url) = self.begin_oauth(server).await?;
        let question = json!({
            "id": "mcp-oauth",
            "question": format!("Authorize MCP server '{}'?\n\nOpen this URL in your browser to approve access:\n\n{}", server.name, url),
            "header": "Authorization needed",
            "detail": "A temporary localhost callback completes the login automatically once you approve. Deny to skip MCP tools from this server.",
            "options": ["Approve", "Deny"],
        });
        let answers = ctx
            .questions
            .ask(&ctx.chat_id, vec![question], 300)
            .await
            .map_err(|error| format!("MCP OAuth for '{}' not approved: {error}", server.name))?;
        let approved = answers.iter().any(|answer| {
            answer
                .get("selected")
                .and_then(Value::as_array)
                .is_some_and(|selected| {
                    selected.iter().any(|item| {
                        item.as_str()
                            .is_some_and(|value| value.eq_ignore_ascii_case("approve"))
                    })
                })
        });
        if !approved {
            return Err(format!("MCP OAuth for '{}' was not approved", server.name));
        }
        let callback = wait_for_oauth_callback(listener, Duration::from_secs(300)).await?;
        oauth
            .handle_callback_with_issuer(&callback.code, &callback.state, callback.iss.as_deref())
            .await
            .map_err(|error| format!("MCP OAuth callback failed for '{}': {error}", server.name))?;
        // Persist refresh credentials so the next restart reconnects silently.
        match oauth.get_credentials().await {
            Ok((client_id, Some(token_response))) => {
                self.persist_oauth_credentials(server, &client_id, &token_response)
                    .await;
            }
            Ok((_, None)) => {}
            Err(error) => {
                tracing::debug!("[mcp] OAuth credential snapshot failed: {error}");
            }
        }
        let manager = oauth.into_authorization_manager().ok_or_else(|| {
            format!(
                "MCP OAuth for '{}' did not yield an authorization manager",
                server.name
            )
        })?;
        let auth_client =
            rmcp::transport::auth::AuthClient::new(reqwest013::Client::default(), manager);
        let transport = rmcp::transport::StreamableHttpClientTransport::with_client(
            auth_client,
            rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(
                server.config.url.clone(),
            ),
        );
        self.install_authorized(server, transport).await
    }

    /// Begins an integration OAuth attempt for an MCP server
    /// (upstream `integration.oauth.connect`): returns the Attempt
    /// shape; the browser callback (or a pasted redirect/code via
    /// `complete_oauth_attempt`) settles it in the background.
    pub async fn begin_oauth_attempt(
        self: &Arc<Self>,
        integration_id: &str,
        label: Option<String>,
    ) -> Result<Value, String> {
        let server = {
            let servers = self
                .servers
                .read()
                .map_err(|_| "MCP server registry lock poisoned".to_string())?;
            servers
                .values()
                .find(|server| {
                    !server.config.url.trim().is_empty()
                        && mcp_integration_id(&server.name, &server.config.url) == integration_id
                })
                .cloned()
                .ok_or_else(|| format!("integration not found: {integration_id}"))?
        };
        if server.config.oauth_disabled {
            return Err(format!(
                "OAuth is disabled for MCP server '{}'",
                server.name
            ));
        }
        let (oauth, listener, url) = self.begin_oauth(&server).await?;
        let expected_state = url
            .split('?')
            .nth(1)
            .unwrap_or_default()
            .split('&')
            .find_map(|pair| pair.strip_prefix("state=").map(url_decode))
            .unwrap_or_default();
        let now = chrono::Utc::now().timestamp_millis();
        let expires = now + 10 * 60 * 1000;
        let attempt_id = {
            let rand: u64 = uuid::Uuid::new_v4().as_u128() as u64;
            format!("con_{now:x}{rand:06x}")
        };
        let _ = &label;
        let entry = Arc::new(std::sync::Mutex::new(OAuthAttempt {
            integration_id: integration_id.to_string(),
            expected_state: expected_state.clone(),
            state: OAuthAttemptState::Pending,
            created_ms: now,
            expires_ms: expires,
            paste: Arc::new(std::sync::Mutex::new(None)),
            notify: Arc::new(tokio::sync::Notify::new()),
            cancel: Arc::new(tokio::sync::Notify::new()),
        }));
        self.oauth_attempts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(attempt_id.clone(), entry.clone());
        let manager = self.clone();
        let attempt_id_task = attempt_id.clone();
        tokio::spawn(async move {
            manager
                .run_oauth_attempt(attempt_id_task, server, oauth, listener)
                .await;
        });
        Ok(json!({
            "attemptID": attempt_id,
            "url": url,
            "instructions": "Open the URL to authorize access. The browser callback completes automatically; or paste the redirect URL or code to finish here.",
            "mode": "auto",
            "paste": true,
            "time": {"created": now, "expires": expires},
        }))
    }

    async fn run_oauth_attempt(
        self: &Arc<Self>,
        attempt_id: String,
        server: Arc<McpServer>,
        mut oauth: rmcp::transport::auth::OAuthState,
        listener: tokio::net::TcpListener,
    ) {
        let entry = {
            let attempts = self
                .oauth_attempts
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            attempts.get(&attempt_id).cloned()
        };
        let Some(entry) = entry else { return };
        let (cancel, notify, paste, expected_state) = {
            let guard = entry.lock().unwrap_or_else(|poison| poison.into_inner());
            (
                guard.cancel.clone(),
                guard.notify.clone(),
                guard.paste.clone(),
                guard.expected_state.clone(),
            )
        };
        let settle = |state: OAuthAttemptState| {
            if let Ok(mut guard) = entry.lock()
                && matches!(guard.state, OAuthAttemptState::Pending)
            {
                guard.state = state;
            }
        };
        let result: Result<(), String> = async {
            let callback_fut = wait_for_oauth_callback(listener, Duration::from_secs(10 * 60));
            tokio::pin!(callback_fut);
            let (code, state, iss) = loop {
                if let Some(raw) = paste
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .take()
                {
                    break parse_pasted_code(&raw, &expected_state);
                }
                tokio::select! {
                    biased;
                    _ = cancel.notified() => {
                        return Err("cancelled".to_string());
                    }
                    _ = notify.notified() => {}
                    cb = &mut callback_fut => {
                        let cb = cb?;
                        break (cb.code, cb.state, cb.iss);
                    }
                }
            };
            oauth
                .handle_callback_with_issuer(&code, &state, iss.as_deref())
                .await
                .map_err(|error| format!("MCP OAuth callback failed: {error}"))?;
            match oauth.get_credentials().await {
                Ok((client_id, Some(token_response))) => {
                    self.persist_oauth_credentials(&server, &client_id, &token_response)
                        .await;
                }
                Ok((_, None)) => {}
                Err(error) => {
                    tracing::debug!("[mcp] OAuth credential snapshot failed: {error}");
                }
            }
            let manager = oauth.into_authorization_manager().ok_or_else(|| {
                "MCP OAuth did not yield an authorization manager".to_string()
            })?;
            let auth_client =
                rmcp::transport::auth::AuthClient::new(reqwest013::Client::default(), manager);
            let transport = rmcp::transport::StreamableHttpClientTransport::with_client(
                auth_client,
                rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(
                    server.config.url.clone(),
                ),
            );
            self.install_authorized(&server, transport).await
        }
        .await;
        match result {
            Ok(()) => settle(OAuthAttemptState::Complete),
            Err(error) if error == "cancelled" => {
                settle(OAuthAttemptState::Failed("cancelled".to_string()))
            }
            Err(error) => settle(OAuthAttemptState::Failed(error)),
        }
    }

    fn attempt_entry(
        &self,
        integration_id: &str,
        attempt_id: &str,
    ) -> Option<Arc<std::sync::Mutex<OAuthAttempt>>> {
        let attempts = self
            .oauth_attempts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        attempts
            .get(attempt_id)
            .filter(|entry| {
                entry
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .integration_id
                    == integration_id
            })
            .cloned()
    }

    /// Current attempt status (upstream `integration.oauth.status`),
    /// expiring pending attempts lazily and purging settled ones
    /// after the 60s terminal retention.
    pub fn oauth_attempt_status(&self, integration_id: &str, attempt_id: &str) -> Option<Value> {
        let entry = self.attempt_entry(integration_id, attempt_id)?;
        let mut guard = entry.lock().unwrap_or_else(|poison| poison.into_inner());
        let now = chrono::Utc::now().timestamp_millis();
        if matches!(guard.state, OAuthAttemptState::Pending) && now > guard.expires_ms {
            guard.state = OAuthAttemptState::Expired;
            guard.cancel.notify_waiters();
        }
        let time = json!({"created": guard.created_ms, "expires": guard.expires_ms});
        Some(match &guard.state {
            OAuthAttemptState::Pending => json!({"status": "pending", "time": time}),
            OAuthAttemptState::Complete => json!({"status": "complete", "time": time}),
            OAuthAttemptState::Failed(message) => {
                json!({"status": "failed", "message": message, "time": time})
            }
            OAuthAttemptState::Expired => json!({"status": "expired", "time": time}),
        })
    }

    /// Paste-code completion (upstream `integration.oauth.complete`):
    /// accepts a full redirect URL or a bare code.
    pub fn complete_oauth_attempt(
        &self,
        integration_id: &str,
        attempt_id: &str,
        code: &str,
    ) -> Result<(), String> {
        let entry = self
            .attempt_entry(integration_id, attempt_id)
            .ok_or_else(|| format!("attempt not found: {attempt_id}"))?;
        let guard = entry.lock().unwrap_or_else(|poison| poison.into_inner());
        if !matches!(guard.state, OAuthAttemptState::Pending) {
            return Err(format!("attempt {attempt_id} is no longer pending"));
        }
        *guard
            .paste
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(code.to_string());
        guard.notify.notify_waiters();
        Ok(())
    }

    /// Cancels a pending attempt and drops its registry entry.
    pub fn cancel_oauth_attempt(&self, integration_id: &str, attempt_id: &str) -> bool {
        let Some(entry) = self.attempt_entry(integration_id, attempt_id) else {
            return false;
        };
        entry
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .cancel
            .notify_waiters();
        self.oauth_attempts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(attempt_id);
        true
    }

    /// Attaches a client-hosted MCP server over an accepted socket
    /// (upstream `mcp.attach`): the initialize handshake runs, the
    /// catalog installs, and the entry stacks on any existing
    /// attached entry of the same name. Attachment lives until the
    /// transport closes; a watcher restores the previous entry.
    pub async fn attach_client_mcp(
        self: &Arc<Self>,
        name: String,
        transport: WsClientTransport,
    ) -> Result<(), String> {
        use rmcp::ServiceExt as _;
        let mut server_obj = McpServer::new(
            name.clone(),
            ServerConfig {
                codemode: Some(true),
                approval: "auto".to_string(),
                ..ServerConfig::default()
            },
        );
        server_obj.transport_closed = transport.closed_flag();
        let server = Arc::new(server_obj);
        let handler = StarkMcpHandler {
            changed: server.list_changed.clone(),
            resources_changed: server.resources_changed.clone(),
            prompts_changed: server.prompts_changed.clone(),
            elicit: server.elicit.clone(),
        };
        let service = handler
            .serve(transport)
            .await
            .map_err(|error| format!("client MCP attach failed for '{name}': {error}"))?;
        install_session(&server, RmcpSession { service }, &self.root)
            .await
            .map_err(|error| format!("client MCP attach failed for '{name}': {error}"))?;
        {
            let mut stacks = self
                .attached_stacks
                .write()
                .map_err(|_| "MCP attach registry lock poisoned".to_string())?;
            stacks.entry(name.clone()).or_default().push(server.clone());
        }
        {
            let mut servers = self
                .servers
                .write()
                .map_err(|_| "MCP server registry lock poisoned".to_string())?;
            servers.insert(name.clone(), server.clone());
        }
        // Watcher: when the transport dies, detach (restoring the
        // previous stacked entry, if any).
        let manager = self.clone();
        let watch_name = name.clone();
        let watch_server = server.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let closed = watch_server.transport_closed.load(Ordering::Acquire) || {
                    let guard = watch_server.session.lock().await;
                    match guard.as_ref() {
                        Some(session) => session.service.is_closed(),
                        None => true,
                    }
                };
                if closed {
                    manager.detach_client_mcp(&watch_name, &watch_server).await;
                    return;
                }
            }
        });
        Ok(())
    }

    async fn detach_client_mcp(&self, name: &str, server: &Arc<McpServer>) {
        let previous = {
            let Ok(mut stacks) = self.attached_stacks.write() else {
                return;
            };
            let Some(stack) = stacks.get_mut(name) else {
                return;
            };
            stack.retain(|entry| !Arc::ptr_eq(entry, server));
            let top = stack.last().cloned();
            if stack.is_empty() {
                stacks.remove(name);
            }
            top
        };
        if let Ok(mut servers) = self.servers.write() {
            let is_top = servers
                .get(name)
                .is_some_and(|current| Arc::ptr_eq(current, server));
            if is_top {
                match previous {
                    Some(previous) => {
                        servers.insert(name.to_string(), previous);
                    }
                    None => {
                        servers.remove(name);
                    }
                }
            }
        }
        if let Some(session) = server.session.lock().await.take() {
            close_session(session).await;
        }
    }

    pub async fn upsert_server(
        &self,
        name: &str,
        config: ServerConfig,
    ) -> Result<Vec<Value>, String> {
        if !valid_name(name) {
            return Err("server name must contain only letters, digits, _ or -".to_string());
        }
        let mut cfg = self.load_config();
        cfg.servers.insert(name.to_string(), config.clone());
        self.save_config(&cfg)?;
        self.replace_server(name, config).await;
        Ok(self.status_snapshot())
    }

    pub async fn remove_server(&self, name: &str) -> Result<Vec<Value>, String> {
        let mut cfg = self.load_config();
        cfg.servers.remove(name);
        self.save_config(&cfg)?;
        let old = self
            .servers
            .write()
            .ok()
            .and_then(|mut servers| servers.remove(name));
        if let Some(server) = old
            && let Some(session) = server.session.lock().await.take()
        {
            close_session(session).await;
        }
        Ok(self.status_snapshot())
    }

    /// Runtime connect (upstream `mcp.connect`): overrides a disabled
    /// configuration until restart. No config file change.
    pub async fn connect_server_runtime(&self, name: &str) -> Result<Vec<Value>, String> {
        let server = self.server_for(name)?;
        server.force_connect.store(true, Ordering::Release);
        if server.status() != "connected" {
            self.connect_server(server).await;
        }
        Ok(self.status_snapshot())
    }

    /// Runtime disconnect (upstream `mcp.disconnect`): stops the
    /// session and removes its tools from the surface; status reads
    /// `disabled` until reconnected. Config is untouched.
    pub async fn disconnect_server_runtime(&self, name: &str) -> Result<Vec<Value>, String> {
        let server = self.server_for(name)?;
        if let Some(session) = server.session.lock().await.take() {
            close_session(session).await;
        }
        for cache in [
            &server.tools,
            &server.resources,
            &server.templates,
            &server.prompts,
        ] {
            if let Ok(mut guard) = cache.write() {
                guard.clear();
            }
        }
        server.set_status("disabled", "");
        Ok(self.status_snapshot())
    }

    pub async fn restart_server(&self, name: &str) -> Result<Vec<Value>, String> {
        let config = self
            .load_config()
            .servers
            .get(name)
            .cloned()
            .ok_or_else(|| format!("server '{name}' not configured"))?;
        self.replace_server(name, config).await;
        Ok(self.status_snapshot())
    }

    async fn replace_server(&self, name: &str, config: ServerConfig) {
        let old = self.servers.write().ok().and_then(|mut servers| {
            let old = servers.remove(name);
            servers.insert(
                name.to_string(),
                Arc::new(McpServer::new(name.to_string(), config)),
            );
            old
        });
        if let Some(old) = old
            && let Some(session) = old.session.lock().await.take()
        {
            close_session(session).await;
        }
        let server = self
            .servers
            .read()
            .ok()
            .and_then(|servers| servers.get(name).cloned());
        if let Some(server) = server {
            seed_retained(&self.root, &server);
            self.connect_server(server).await;
        }
    }
}

pub fn init(root: impl Into<std::path::PathBuf>) -> Arc<McpManager> {
    McpManager::init(root)
}

pub fn tool_specs_for_scope(scope: &str) -> Vec<Value> {
    McpManager::global()
        .map(|manager| manager.tool_specs_for_scope(scope))
        .unwrap_or_default()
}

pub fn codemode_tool_specs_for_scope(scope: &str) -> Vec<Value> {
    McpManager::global()
        .map(|manager| manager.codemode_tool_specs_for_scope(scope))
        .unwrap_or_default()
}

/// Code Mode namespace descriptions: each connected server's `instructions`
/// text under its server name (upstream inventory `Namespace.description`).
pub fn codemode_namespace_descriptions() -> BTreeMap<String, String> {
    // Built-in namespace descriptions (upstream draft.namespace calls in
    // tool plugins), extended with live MCP server instructions.
    let mut descriptions: BTreeMap<String, String> = BTreeMap::from([(
        "opencode".to_string(),
        "Tools for managing OpenCode itself, such as working with sessions and worktrees, searching the available models, and reading MCP resources.".to_string(),
    )]);
    if let Some(manager) = McpManager::global() {
        descriptions.extend(manager.namespace_descriptions());
    }
    descriptions
}

pub fn is_codemode_tool(name: &str) -> bool {
    McpManager::global()
        .map(|manager| manager.is_codemode_tool(name))
        .unwrap_or(false)
}

/// Rank specs by case-insensitive token match on name + description.
pub(crate) fn rank_tools(specs: &[Value], query: &str, limit: usize) -> Vec<Value> {
    let limit = limit.clamp(1, 20);
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|term| term.to_ascii_lowercase())
        .filter(|term| !term.is_empty())
        .collect();
    let mut scored: Vec<(usize, &Value)> = specs
        .iter()
        .map(|spec| {
            let function = spec.get("function").unwrap_or(&Value::Null);
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let description = function
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let score = if terms.is_empty() {
                1
            } else {
                terms
                    .iter()
                    .map(|term| {
                        let mut score = 0;
                        if name.contains(term) {
                            score += 3;
                        }
                        if description.contains(term) {
                            score += 1;
                        }
                        score
                    })
                    .sum()
            };
            (score, spec)
        })
        .filter(|(score, _)| *score > 0)
        .collect();
    scored.sort_by_key(|left| std::cmp::Reverse(left.0));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, spec)| spec.clone())
        .collect()
}

/// `tool_search`: find MCP tools by keyword, return their schemas, and enable
/// them for the next provider request.
/// Media mime essences upstream surfaces as file parts to the model.
const MCP_MEDIA_MIMES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "application/pdf",
];

fn mime_essence(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// `opencode.list_mcp_resources` (upstream `list_mcp_resources`):
/// catalog across servers visible to this scope; `ui://` app views are
/// client UI, not model content, and are filtered out.
pub async fn list_mcp_resources(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let Some(manager) = McpManager::global() else {
        let empty = json!({"resources": [], "templates": []});
        return ToolOutcome::ok(empty.to_string()).with_metadata(empty);
    };
    let only = args.get("server").and_then(Value::as_str);
    let catalog = match only {
        Some(name) => manager
            .resources_for_server(name)
            .unwrap_or(json!({"resources": [], "templates": []})),
        None => manager.resource_catalog(),
    };
    let visible = |entry: &Value| {
        let server_name = entry.get("server").and_then(Value::as_str).unwrap_or("");
        let uri = entry
            .get("uri")
            .or_else(|| entry.get("uriTemplate"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if uri.starts_with("ui://") {
            return false;
        }
        manager
            .servers
            .read()
            .ok()
            .and_then(|servers| servers.get(server_name).cloned())
            .is_some_and(|server| scope_matches(&server.config.scopes, &ctx.scope))
    };
    let filter = |key: &str| -> Vec<Value> {
        catalog
            .get(key)
            .and_then(Value::as_array)
            .map(|items| items.iter().filter(|e| visible(e)).cloned().collect())
            .unwrap_or_default()
    };
    let output = json!({
        "resources": filter("resources"),
        "templates": filter("templates"),
    });
    ToolOutcome::ok(output.to_string()).with_metadata(output)
}

/// `opencode.read_mcp_resource` (upstream `read_mcp_resource`): full
/// contents; text parts render `[Resource <uri>]`, media blobs render
/// a `[Resource <uri> (<mime>)]` line (upstream sends a file part;
/// Stark tool outcomes are text + metadata — documented divergence).
/// The structured `ResourceContent` rides metadata.
pub async fn read_mcp_resource(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let server_name = args.get("server").and_then(Value::as_str).unwrap_or("");
    let uri = args.get("uri").and_then(Value::as_str).unwrap_or("");
    if server_name.is_empty() || uri.is_empty() {
        return ToolOutcome::err("Error: read_mcp_resource requires `server` and `uri`");
    }
    if uri.starts_with("skill://") {
        return ToolOutcome::err(format!(
            "Error: {uri} is a file of a skill, not an MCP resource. Read it with the read tool at that exact path."
        ));
    }
    let Some(manager) = McpManager::global() else {
        return ToolOutcome::err(format!(
            "Error: MCP server \"{server_name}\" is not connected or does not expose resources"
        ));
    };
    match manager.read_resource(server_name, uri, ctx).await {
        Ok(content) => {
            let mut lines: Vec<String> = Vec::new();
            if let Some(parts) = content.get("contents").and_then(Value::as_array) {
                for part in parts {
                    let part_uri = part.get("uri").and_then(Value::as_str).unwrap_or(uri);
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        lines.push(format!("[Resource {part_uri}]\n{text}"));
                    } else if part.get("type").and_then(Value::as_str) == Some("blob") {
                        let mime = part
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let essence = mime_essence(mime);
                        if MCP_MEDIA_MIMES.contains(&essence.as_str()) {
                            lines.push(format!("[Resource {part_uri} ({essence})]"));
                        }
                    }
                }
            }
            let text = if lines.is_empty() {
                content.to_string()
            } else {
                lines.join("\n")
            };
            ToolOutcome::ok(text).with_metadata(content)
        }
        Err(error) => ToolOutcome::err(format!(
            "Error: Unable to read MCP resource {server_name}:{uri}: {error}"
        )),
    }
}

pub async fn search_tools(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(8)
        .clamp(1, 20) as usize;
    let Some(manager) = McpManager::global() else {
        return ToolOutcome::ok("[MCP] no MCP servers are configured".to_string());
    };
    let specs = manager.search(&ctx.scope, &query, limit);
    if specs.is_empty() {
        return ToolOutcome::ok(format!(
            "[MCP] no tools matched '{query}'. Try a broader keyword."
        ));
    }
    if let Ok(mut active) = ctx.active_mcp.lock() {
        for spec in &specs {
            if let Some(name) = spec
                .get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
            {
                active.insert(name.to_string());
            }
        }
    }
    let functions: Vec<Value> = specs
        .iter()
        .filter_map(|spec| spec.get("function").cloned())
        .collect();
    ToolOutcome::ok(format!(
        "[MCP TOOLS] {} tool(s) enabled for the next request. Call them by the full name.\n{}",
        functions.len(),
        serde_json::to_string_pretty(&functions).unwrap_or_else(|_| "[]".to_string())
    ))
}

pub async fn call(fq_name: &str, args: &Value, ctx: &ToolContext) -> ToolOutcome {
    let Some(manager) = McpManager::global() else {
        return ToolOutcome::err_class(ToolErrorClass::Transport, "Error: MCP is not initialized");
    };
    match manager.call(fq_name, args.clone(), ctx).await {
        // Pi-class budget (50KB / 2000 lines, line-aware head + tail with
        // omitted counts) instead of the old 20k head-only cut: truncation
        // must never hide what the agent needs.
        Ok(text) => ToolOutcome::ok(truncate_tool_output(&text).text),
        Err(error) => {
            // Transport faults and auth challenges are not the tool's answer;
            // everything else is a normal tool error the model should read.
            let class = if is_auth_error(&error) {
                ToolErrorClass::Blocked
            } else if transport_failure(&error) {
                ToolErrorClass::Transport
            } else {
                ToolErrorClass::Tool
            };
            ToolOutcome::err_class(
                class,
                format!(
                    "Error: MCP call failed: {error}. Check the server status; restart or reconnect the MCP server, then retry."
                ),
            )
        }
    }
}

fn transport_failure(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.contains("broken pipe")
        || error.contains("connection")
        || error.contains("channel closed")
        || error.contains("closed")
        || error.contains("eof")
        || error.contains("timed out")
        || error.contains("timeout")
}

/// True when the server rejected the call because the tool is not in its
/// current catalog: our cache is stale and a refresh may fix it.
fn is_unknown_tool_error(error: &str) -> bool {
    error.to_ascii_lowercase().contains("unknown tool")
}

/// True when the tool-name sets differ (order-insensitive). Additions and
/// removals both invalidate the cached provider specs.
fn tool_names_changed(old: &[Value], new: &[Value]) -> bool {
    if old.len() != new.len() {
        return true;
    }
    let mut old_names: Vec<&str> = old
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .collect();
    let mut new_names: Vec<&str> = new
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .collect();
    old_names.sort_unstable();
    new_names.sort_unstable();
    old_names != new_names
}

/// Resolve a requested tool name against the cached `tools/list` result:
/// exact match first, then the sanitized form used in `mcp__server__tool`
/// names. Falls back to the requested name so the server can report the
/// real error (e.g. unknown tool after a catalog change).
fn resolve_cached_tool(cached: &[Value], tool_name: &str) -> String {
    cached
        .iter()
        .find_map(|tool| {
            let name = tool.get("name").and_then(Value::as_str)?;
            (name == tool_name || sanitize(name) == tool_name).then(|| name.to_string())
        })
        .unwrap_or_else(|| tool_name.to_string())
}

#[allow(dead_code)]
fn truncate_output(value: &str, cap: usize) -> String {
    let count = value.chars().count();
    if count <= cap {
        return value.to_string();
    }
    let mut out: String = value.chars().take(cap).collect();
    out.push_str(&format!(
        "\n[MCP output truncated at {cap} chars; {count} chars total. Request a narrower query or page the result.]"
    ));
    out
}

/// MCP Apps view for a raw tool definition (upstream `appView` in
/// tool/mcp.ts): the `ui://` resource URI from `_meta.ui` (or the
/// deprecated `_meta["ui/resourceUri"]`) and the visibility list
/// (default model+app).
pub fn app_view(tool: &Value) -> (Option<String>, Vec<String>) {
    let meta = tool.get("_meta");
    let ui = meta.and_then(|m| m.get("ui")).and_then(Value::as_object);
    let uri = ui
        .and_then(|ui| ui.get("resourceUri"))
        .and_then(Value::as_str)
        .or_else(|| {
            meta.and_then(|m| m.get("ui/resourceUri"))
                .and_then(Value::as_str)
        })
        .filter(|uri| uri.starts_with("ui://"))
        .map(str::to_string);
    let visibility = ui
        .and_then(|ui| ui.get("visibility"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .filter(|items| !items.is_empty())
        .unwrap_or_else(|| vec!["model".to_string(), "app".to_string()]);
    (uri, visibility)
}

fn tool_spec(server: &str, tool: &str, definition: &Value) -> Value {
    let description = definition
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("MCP tool");
    let schema = definition
        .get("inputSchema")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let properties = schema
        .get("properties")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let required = schema.get("required").cloned().unwrap_or_else(|| json!([]));
    let mut spec = json!({
        "type": "function",
        "function": {
            "name": fq_name(server, tool),
            "description": truncate(description, 400),
            "parameters": {"type": "object", "properties": properties, "required": required},
        }
    });
    // MCP Apps: carry the tool's `_meta` beside `function` (the
    // provider request builder forwards only `function`), so the
    // desktop can find the app view resource URI.
    if stark_config::flags::enabled("mcp_apps")
        && let Some(meta) = definition.get("_meta")
    {
        spec["_meta"] = meta.clone();
    }
    spec
}

fn fq_name(server: &str, tool: &str) -> String {
    format!("mcp__{}__{}", sanitize(server), sanitize(tool))
}

fn parse_fq(name: &str) -> Result<(String, String), String> {
    let mut parts = name.split("__");
    if parts.next() != Some("mcp") {
        return Err(format!("invalid MCP tool name '{name}'"));
    }
    let server = parts
        .next()
        .ok_or_else(|| format!("invalid MCP tool name '{name}'"))?;
    let tool = parts.collect::<Vec<_>>().join("__");
    if server.is_empty() || tool.is_empty() {
        return Err(format!("invalid MCP tool name '{name}'"));
    }
    Ok((server.to_string(), tool))
}

fn sanitize(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    let cleaned = cleaned.trim_matches('_').to_string();
    if cleaned.is_empty() {
        "x".to_string()
    } else {
        cleaned
    }
}

fn valid_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

fn canonical_scope(scope: &str) -> String {
    let scope = scope.trim().to_ascii_lowercase();
    if scope == "dev" {
        "developer".to_string()
    } else {
        scope
    }
}

fn scope_matches(scopes: &[String], scope: &str) -> bool {
    if scopes.is_empty() {
        return true;
    }
    let scope = canonical_scope(scope);
    scopes
        .iter()
        .any(|candidate| canonical_scope(candidate) == scope)
}

fn truncate(value: &str, cap: usize) -> String {
    value.chars().take(cap).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn catalog_reads_retry_only_transient_failures() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let attempts = Arc::new(AtomicUsize::new(0));
        let result = retry_mcp_read(|| {
            let attempts = attempts.clone();
            async move {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                if attempt < 3 {
                    Err("HTTP 503 service unavailable".to_string())
                } else {
                    Ok("ok")
                }
            }
        })
        .await;
        assert_eq!(result.as_deref(), Ok("ok"));
        assert_eq!(attempts.load(Ordering::SeqCst), 3);

        let attempts = Arc::new(AtomicUsize::new(0));
        let result: Result<(), String> = retry_mcp_read(|| {
            let attempts = attempts.clone();
            async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err("invalid params".to_string())
            }
        })
        .await;
        assert_eq!(result, Err("invalid params".to_string()));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn bus_hook_publishes_status_and_experimental_events() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::<(String, Value)>::new()));
        let sink = captured.clone();
        set_mcp_bus_hook(Arc::new(move |event_type, data| {
            sink.lock().unwrap().push((event_type, data));
        }));

        // Settled transitions publish; transient/no-op do not.
        let server = McpServer::new("bus-srv".to_string(), ServerConfig::default());
        server.set_status("starting", "");
        server.set_status("connected", "");
        server.set_status("connected", "");

        // Routed experimental events publish with stream identity.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let stream = Arc::new(OpenEventStream {
            queue: tx,
            heard: Arc::new(std::sync::Mutex::new(None)),
            silence: std::sync::Mutex::new(std::time::Duration::from_secs(60)),
            server: "bus-srv".to_string(),
        });
        event_streams()
            .lock()
            .unwrap()
            .insert("sub-bus-1".to_string(), stream);
        let notification = rmcp::model::CustomNotification {
            extensions: rmcp::model::Extensions::default(),
            method: "notifications/events/event".to_string(),
            params: Some(json!({
                "eventId": "ev-1",
                "name": "thing",
                "timestamp": "2026-01-01T00:00:00Z",
                "data": {"a": 1},
                "cursor": "c-9",
                "_meta": {"io.modelcontextprotocol/subscriptionId": "sub-bus-1"},
            })),
        };
        crate::mcp_events::route_event_notification(&notification);
        let message = rx.try_recv().expect("stream receives event");
        assert!(matches!(
            message,
            crate::mcp_events::EventMessage::Event { .. }
        ));
        event_streams().lock().unwrap().remove("sub-bus-1");

        let events = captured.lock().unwrap();
        let status: Vec<&Value> = events
            .iter()
            .filter(|(kind, data)| kind == "mcp.status.changed" && data["server"] == "bus-srv")
            .map(|(_, data)| data)
            .collect();
        assert_eq!(status.len(), 1, "{events:?}");
        let experimental: Vec<&Value> = events
            .iter()
            .filter(|(kind, data)| kind == "experimental.mcp.event" && data["id"] == "sub-bus-1")
            .map(|(_, data)| data)
            .collect();
        assert_eq!(experimental.len(), 1, "{events:?}");
        assert_eq!(experimental[0]["server"], "bus-srv");
        assert_eq!(experimental[0]["eventId"], "ev-1");
        assert_eq!(experimental[0]["cursor"], "c-9");
    }

    #[test]
    fn codemode_mcp_partition_respects_server_config() {
        let manager = McpManager {
            root: std::path::PathBuf::new(),
            servers: RwLock::new(BTreeMap::new()),

            store: RwLock::new(None),
            oauth_attempts: std::sync::Mutex::new(BTreeMap::new()),
            attached_stacks: RwLock::new(BTreeMap::new()),
        };
        let code = ServerConfig {
            scopes: vec!["developer".to_string()],
            ..ServerConfig::default()
        };
        let code = Arc::new(McpServer::new("code".to_string(), code));
        *code.status.write().unwrap() = "connected".to_string();
        *code.tools.write().unwrap() = vec![json!({
            "name": "lookup",
            "description": "Look something up",
            "inputSchema": {"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]}
        })];
        let direct = ServerConfig {
            scopes: vec!["developer".to_string()],
            codemode: Some(false),
            ..ServerConfig::default()
        };
        let direct = Arc::new(McpServer::new("direct".to_string(), direct));
        *direct.status.write().unwrap() = "connected".to_string();
        *direct.tools.write().unwrap() = vec![json!({
            "name": "plain",
            "description": "Plain direct tool",
            "inputSchema": {"type": "object"}
        })];
        manager
            .servers
            .write()
            .unwrap()
            .insert("code".to_string(), code);
        manager
            .servers
            .write()
            .unwrap()
            .insert("direct".to_string(), direct);

        let names = |specs: Vec<Value>| -> Vec<String> {
            specs
                .into_iter()
                .filter_map(|spec| {
                    spec.pointer("/function/name")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect()
        };
        assert_eq!(
            names(manager.codemode_tool_specs_for_scope("developer")),
            vec!["mcp__code__lookup"]
        );
        assert_eq!(
            names(manager.tool_specs_for_scope("developer")),
            vec!["mcp__code__lookup", "mcp__direct__plain"]
        );
        assert!(manager.is_codemode_tool("mcp__code__lookup"));
        assert!(!manager.is_codemode_tool("mcp__direct__plain"));
    }

    #[test]
    fn transport_failures_are_distinguished_from_tool_errors() {
        assert!(transport_failure("MCP server closed stdout"));
        assert!(transport_failure("MCP tool x timed out"));
        assert!(transport_failure("failed to write stdin: broken pipe"));
        assert!(!transport_failure("tool returned an error: invalid input"));
    }

    #[test]
    fn list_changed_flag_round_trips() {
        let server = McpServer::new("fake".to_string(), ServerConfig::default());
        assert!(!server.take_changed());
        server.list_changed.store(true, Ordering::Release);
        assert!(server.take_changed());
        assert!(!server.take_changed());
    }

    #[test]
    fn unknown_tool_errors_trigger_refresh() {
        assert!(is_unknown_tool_error("MCP error: Unknown tool: read_thing"));
        assert!(is_unknown_tool_error("unknown tool 'x'"));
        assert!(!is_unknown_tool_error(
            "tool returned an error: invalid input"
        ));
        assert!(!is_unknown_tool_error("MCP tool x timed out"));
    }

    #[test]
    fn auth_errors_trigger_login_flow() {
        assert!(is_auth_error(
            "authorization required: Bearer realm=\"mcp\""
        ));
        assert!(is_auth_error("HTTP 401 authorization required"));
        assert!(is_auth_error("MCP error Insufficient scope"));
        assert!(is_auth_error("OAuth refresh token was rejected"));
        assert!(is_auth_error("token refresh failed: timeout"));
        assert!(!is_auth_error("tool returned an error: invalid input"));
        assert!(!is_auth_error("MCP tool x timed out"));
        assert!(!is_auth_error("unknown tool 'x'"));
    }

    #[test]
    fn oauth_callback_query_is_parsed() {
        let parsed = parse_oauth_callback(
            "GET /callback?code=abc%201&state=xyz&iss=https%3A%2F%2Fidp HTTP/1.1",
        )
        .unwrap();
        assert_eq!(parsed.code, "abc 1");
        assert_eq!(parsed.state, "xyz");
        assert_eq!(parsed.iss.as_deref(), Some("https://idp"));
        // State is required to prevent CSRF confusion.
        assert!(parse_oauth_callback("GET /callback?code=only HTTP/1.1").is_none());
        assert!(parse_oauth_callback("garbage").is_none());
        assert!(parse_oauth_callback("").is_none());
        assert_eq!(url_decode("a+b%2Fc"), "a b/c");
        assert_eq!(url_decode("plain"), "plain");
    }

    #[test]
    fn oauth_token_path_is_filename_safe() {
        let path = oauth_token_path(std::path::Path::new("/root"), "../../evil");
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("evil.json")
        );
        let path = oauth_token_path(std::path::Path::new("/root"), "ok-name_1");
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("ok-name_1.json")
        );
    }

    #[test]
    fn catalog_changes_are_detected_by_name_set() {
        let old = vec![json!({"name": "a"}), json!({"name": "b"})];
        assert!(!tool_names_changed(
            &old,
            &[json!({"name": "b"}), json!({"name": "a"})]
        ));
        assert!(tool_names_changed(&old, &[json!({"name": "a"})]));
        assert!(tool_names_changed(
            &old,
            &[json!({"name": "a"}), json!({"name": "c"})]
        ));
        assert!(tool_names_changed(&[], &[json!({"name": "a"})]));
        assert!(!tool_names_changed(&[], &[]));
    }

    #[test]
    fn cached_tool_names_resolve_exact_then_sanitized() {
        let cached = vec![json!({"name": "read/thing"}), json!({"name": "other"})];
        assert_eq!(resolve_cached_tool(&cached, "read/thing"), "read/thing");
        assert_eq!(resolve_cached_tool(&cached, "read_thing"), "read/thing");
        // Unknown names pass through so the server reports the real error.
        assert_eq!(resolve_cached_tool(&cached, "missing"), "missing");
    }

    #[test]
    fn tool_search_ranks_name_matches_first() {
        let specs = vec![
            json!({"function": {"name": "mcp__gh__create_issue", "description": "Open a GitHub issue"}}),
            json!({"function": {"name": "mcp__db__query", "description": "Run SQL"}}),
        ];
        let hits = rank_tools(&specs, "create issue", 8);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(
            hits[0]["function"]["name"].as_str(),
            Some("mcp__gh__create_issue")
        );
        // Empty query lists everything up to the limit.
        assert_eq!(rank_tools(&specs, "", 8).len(), 2);
        assert_eq!(rank_tools(&specs, "run sql", 1).len(), 1);
    }

    #[test]
    fn fq_names_round_trip_and_sanitize() {
        let name = fq_name("my server", "read/thing");
        assert_eq!(name, "mcp__my_server__read_thing");
        let (server, tool) = parse_fq(&name).unwrap();
        assert_eq!(server, "my_server");
        assert_eq!(tool, "read_thing");
        assert!(parse_fq("not_mcp").is_err());
    }

    #[test]
    fn scopes_are_canonical_and_empty_is_global() {
        assert!(scope_matches(&[], "anything"));
        assert!(scope_matches(&["developer".to_string()], "Dev"));
        assert!(scope_matches(&["Dev".to_string()], "developer"));
        assert!(!scope_matches(&["ui".to_string()], "developer"));
    }

    #[test]
    fn app_view_parsing_and_meta_carry() {
        // SAFETY: same-process test flag flip; resolution re-reads env.
        unsafe { std::env::set_var("OPENCODE_FLAGS", "mcp_apps") };
        let definition = json!({
            "name": "viewer",
            "description": "View",
            "inputSchema": {"type": "object", "properties": {}},
            "_meta": {"ui": {"resourceUri": "ui://view", "visibility": ["app"]}},
        });
        let (uri, visibility) = app_view(&definition);
        assert_eq!(uri.as_deref(), Some("ui://view"));
        assert_eq!(visibility, vec!["app"]);
        let spec = tool_spec("srv", "viewer", &definition);
        assert_eq!(spec["_meta"]["ui"]["resourceUri"], "ui://view");
        // Deprecated spelling + defaults.
        let legacy = json!({"_meta": {"ui/resourceUri": "ui://old"}});
        assert_eq!(app_view(&legacy).0.as_deref(), Some("ui://old"));
        assert_eq!(app_view(&json!({})).1, vec!["model", "app"]);
        assert_eq!(
            app_view(&json!({"_meta": {"ui": {"resourceUri": "https://x"}}})).0,
            None
        );
    }

    #[test]
    fn tool_spec_uses_remote_schema() {
        let spec = tool_spec(
            "srv",
            "search",
            &json!({
                "description": "Search",
                "inputSchema": {"properties": {"q": {"type": "string"}}, "required": ["q"]}
            }),
        );
        assert_eq!(spec["function"]["name"], "mcp__srv__search");
        assert_eq!(spec["function"]["parameters"]["required"][0], "q");
    }

    #[test]
    fn retained_catalog_round_trips_and_keys_stably() {
        let dir = tempfile::tempdir().unwrap();
        let local = ServerConfig {
            command: "node".to_string(),
            args: vec!["s.mjs".to_string()],
            env: BTreeMap::from([("A".to_string(), "1".to_string())]),
            ..ServerConfig::default()
        };
        let key = retained_key(&local);
        // Timeout/protocol changes do not change the key (upstream).
        let retimed = ServerConfig {
            startup_timeout_sec: 99.0,
            protocol: Some("legacy".to_string()),
            ..local.clone()
        };
        assert_eq!(retained_key(&retimed), key);
        // Command changes do.
        let other = ServerConfig {
            args: vec!["other.mjs".to_string()],
            ..local.clone()
        };
        assert_ne!(retained_key(&other), key);

        let tools = vec![json!({"name": "echo"})];
        save_retained(dir.path(), &local, &tools, Some("be brief"));
        let (loaded, instructions) = load_retained(dir.path(), &local).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(instructions.as_deref(), Some("be brief"));

        // Seeded server serves retained specs while not connected,
        // and never while disabled.
        let server = Arc::new(McpServer::new("fake".to_string(), local.clone()));
        seed_retained(dir.path(), &server);
        assert!(server.retained_seeded.load(Ordering::Acquire));
        let manager = McpManager {
            root: dir.path().to_path_buf(),
            servers: RwLock::new(BTreeMap::from([("fake".to_string(), server.clone())])),

            store: RwLock::new(None),
            oauth_attempts: std::sync::Mutex::new(BTreeMap::new()),
            attached_stacks: RwLock::new(BTreeMap::new()),
        };
        server.set_status("starting", "");
        assert_eq!(manager.tool_specs_for_scope("developer").len(), 1);
        server.set_status("failed", "down");
        assert_eq!(manager.tool_specs_for_scope("developer").len(), 1);
        server.set_status("disabled", "");
        assert_eq!(manager.tool_specs_for_scope("developer").len(), 0);
    }

    #[test]
    fn paste_code_parsing() {
        let (code, state, iss) = parse_pasted_code(
            "http://127.0.0.1:8976/callback?code=abc%201&state=xyz&iss=https%3A%2F%2Fidp",
            "expected",
        );
        assert_eq!(code, "abc 1");
        assert_eq!(state, "xyz");
        assert_eq!(iss.as_deref(), Some("https://idp"));
        assert_eq!(
            parse_pasted_code("bare-code", "expected"),
            ("bare-code".to_string(), "expected".to_string(), None)
        );
    }

    #[test]
    fn tool_result_shaping_preserves_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("media");
        // Text + resource_link + embedded text resource.
        let shaped = shape_tool_result(
            &json!({"content": [
                {"type": "text", "text": "hello"},
                {"type": "resource_link", "uri": "docs://guide", "name": "Guide"},
                {"type": "resource", "resource": {"uri": "docs://a", "text": "body", "mimeType": "text/plain"}},
            ]}),
            &media,
            false,
        )
        .unwrap();
        assert_eq!(shaped, "hello\ndocs://guide\n[Resource docs://a]\nbody");

        // Textual blob decodes inline; binary blob saves to a file.
        let shaped = shape_tool_result(
            &json!({"content": [
                {"type": "resource", "resource": {"uri": "cfg://x", "blob": "eyJhIjoxfQ==", "mimeType": "application/json"}},
                {"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"},
            ]}),
            &media,
            false,
        )
        .unwrap();
        assert!(
            shaped.contains("[Resource cfg://x (application/json)]"),
            "{shaped}"
        );
        assert!(shaped.contains("{\"a\":1}"), "{shaped}");
        assert!(
            shaped.contains("[Binary resource content (image/png, 8 bytes) saved to"),
            "{shaped}"
        );
        let saved: Vec<_> = std::fs::read_dir(&media).unwrap().collect();
        assert_eq!(saved.len(), 1);
        assert!(
            saved[0]
                .as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|e| e == "png")
        );

        // Errors keep text parts only.
        let err = shape_tool_result(
            &json!({"isError": true, "content": [
                {"type": "text", "text": "boom"},
                {"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"},
            ]}),
            &media,
            false,
        )
        .unwrap_err();
        assert_eq!(err, "boom");

        // structuredContent wins in Code Mode (even with text), and wins in
        // direct calls only when no text block exists; no text defaults.
        let structured = json!({
            "isError": true,
            "content": [{"type": "text", "text": "denied"}],
            "structuredContent": {"code": "E_DENIED", "retry": false}
        });
        assert_eq!(
            shape_tool_result(&structured, &media, true).unwrap_err(),
            "{\"code\":\"E_DENIED\",\"retry\":false}"
        );
        assert_eq!(
            shape_tool_result(&structured, &media, false).unwrap_err(),
            "denied"
        );
        let structured_only = json!({
            "isError": true,
            "content": [],
            "structuredContent": {"code": "E_EMPTY"}
        });
        assert_eq!(
            shape_tool_result(&structured_only, &media, false).unwrap_err(),
            "{\"code\":\"E_EMPTY\"}"
        );
        let bare = json!({"isError": true, "content": []});
        assert_eq!(
            shape_tool_result(&bare, &media, false).unwrap_err(),
            "MCP tool returned an error"
        );
    }

    #[test]
    fn tool_idempotent_reads_annotations() {
        let server = McpServer::new("srv".to_string(), ServerConfig::default());
        *server.tools.write().unwrap() = vec![
            json!({"name": "reader", "annotations": {"readOnlyHint": true}}),
            json!({"name": "writer", "annotations": {"idempotentHint": true}}),
            json!({"name": "mutator", "annotations": {"readOnlyHint": false}}),
            json!({"name": "plain"}),
        ];
        let manager = McpManager {
            root: std::path::PathBuf::new(),
            servers: RwLock::new(BTreeMap::from([("srv".to_string(), Arc::new(server))])),

            store: RwLock::new(None),
            oauth_attempts: std::sync::Mutex::new(BTreeMap::new()),
            attached_stacks: RwLock::new(BTreeMap::new()),
        };
        assert!(manager.tool_idempotent("mcp__srv__reader"));
        assert!(manager.tool_idempotent("mcp__srv__writer"));
        assert!(!manager.tool_idempotent("mcp__srv__mutator"));
        assert!(!manager.tool_idempotent("mcp__srv__plain"));
        assert!(!manager.tool_idempotent("mcp__srv__missing"));
        assert!(!manager.tool_idempotent("not_mcp"));
    }

    #[test]
    fn upstream_config_shapes_parse() {
        // Local: command array, environment, ms timeouts, disabled.
        let local: ServerConfig = serde_json::from_value(json!({
            "type": "local",
            "command": ["node", "server.mjs", "--flag"],
            "environment": {"A": "1"},
            "cwd": "/work",
            "disabled": true,
            "codemode": false,
            "timeout": {"startup": 5000, "catalog": 3000, "execution": 120000},
            "protocol": "legacy",
            "pool": true
        }))
        .unwrap();
        assert_eq!(local.command, "node");
        assert_eq!(local.args, vec!["server.mjs", "--flag"]);
        assert_eq!(local.env["A"], "1");
        assert_eq!(local.cwd, "/work");
        assert!(local.disabled);
        assert_eq!(local.codemode, Some(false));
        assert_eq!(local.startup_timeout_sec, 5.0);
        assert_eq!(local.catalog_timeout_sec, 3.0);
        assert_eq!(local.tool_timeout_sec, 120.0);
        assert_eq!(local.protocol.as_deref(), Some("legacy"));
        assert_eq!(local.pool, Some(true));

        // Remote: url, headers, oauth object / false, identity.
        let remote: ServerConfig = serde_json::from_value(json!({
            "type": "remote",
            "url": "https://example.invalid/mcp",
            "headers": {"X-A": "b"},
            "oauth": {"client_id": "cid", "callback_port": 8976, "scope": "read"},
            "identity": "shared-1"
        }))
        .unwrap();
        assert_eq!(remote.url, "https://example.invalid/mcp");
        assert_eq!(remote.http_headers["X-A"], "b");
        assert_eq!(
            remote.oauth.as_ref().unwrap().client_id.as_deref(),
            Some("cid")
        );
        assert_eq!(remote.oauth.as_ref().unwrap().callback_port, Some(8976));
        assert!(!remote.oauth_disabled);
        assert_eq!(remote.identity.as_deref(), Some("shared-1"));

        let no_oauth: ServerConfig = serde_json::from_value(
            json!({"type": "remote", "url": "https://x.invalid", "oauth": false}),
        )
        .unwrap();
        assert!(no_oauth.oauth_disabled);
        assert!(no_oauth.oauth.is_none());

        // Legacy Stark shape keeps working unchanged.
        let legacy: ServerConfig = serde_json::from_value(json!({
            "command": "node", "args": ["a.mjs"], "env_vars": ["HOME"], "startup_timeout_sec": 7
        }))
        .unwrap();
        assert_eq!(legacy.command, "node");
        assert_eq!(legacy.args, vec!["a.mjs"]);
        assert_eq!(legacy.env_vars, vec!["HOME"]);
        assert_eq!(legacy.startup_timeout_sec, 7.0);
        assert!(!legacy.disabled);
    }

    #[test]
    fn config_defaults_are_sane() {
        let config: ServerConfig = serde_json::from_value(json!({"command": "npx"})).unwrap();
        assert_eq!(config.approval, "auto");
        assert_eq!(config.startup_timeout_sec, 10.0);
        assert_eq!(config.tool_timeout_sec, 60.0);
        assert!(valid_name("my-server_1"));
        assert!(!valid_name("bad name"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_bare_commands_use_cmd_shim() {
        assert!(needs_cmd_shim("browse"));
        assert!(needs_cmd_shim("npx"));
        assert!(needs_cmd_shim("thing.cmd"));
        assert!(needs_cmd_shim("thing.bat"));
        assert!(!needs_cmd_shim(r"C:\tools\browse.exe"));
        assert!(!needs_cmd_shim(r"C:\tools\node.exe"));
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_commands_run_directly() {
        assert!(!needs_cmd_shim("browse"));
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use crate::ToolContext;
    use std::sync::Arc;
    use std::time::Duration;

    fn fake_server_script() -> &'static str {
        r#"
import readline from 'node:readline';
import { createHash } from 'node:crypto';

const SKILL_MD = '---\nname: guide\ndescription: Guide skill\n---\n# Guide\nDo the thing.\n';
const REF_MD = '# Reference\nDetails.\n';
const digest = (s) => 'sha256:' + createHash('sha256').update(s).digest('hex');
const SKILL_ENTRY = {
  uri: 'skill://acme/guide/SKILL.md',
  frontmatter: { name: 'guide', description: 'Guide skill' },
  resources: [
    { uri: 'skill://acme/guide/SKILL.md', digest: digest(SKILL_MD), size: Buffer.byteLength(SKILL_MD) },
    { uri: 'skill://acme/guide/ref.md', digest: digest(REF_MD), size: Buffer.byteLength(REF_MD) },
  ],
};

const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const text = line.trim();
  if (!text) return;
  const req = JSON.parse(text);
  const method = req.method;
  let result = {};
  if (method === 'initialize') {
    result = {
      protocolVersion: '2025-06-18',
      capabilities: { extensions: { 'io.modelcontextprotocol/skills': {} } },
      serverInfo: { name: 'fake', title: 'Fake MCP', version: '1' },
      instructions: 'Live instructions from the server.',
    };
  } else if (method === 'tools/list') {
    result = {
      tools: [{
        name: 'echo',
        description: 'Echo text',
        inputSchema: {
          type: 'object',
          properties: { text: { type: 'string' } },
          required: ['text'],
        },
      }],
    };
  } else if (method === 'tools/call') {
    const value = (req.params || {}).arguments?.text ?? '';
    result = { content: [{ type: 'text', text: 'echo:' + value }] };
  } else if (method === 'resources/list') {
    result = { resources: [
      { uri: 'docs://guide', name: 'Guide', description: 'A guide', mimeType: 'text/plain' },
      { uri: 'ui://view', name: 'View', mimeType: 'text/html' },
    ] };
  } else if (method === 'resources/templates/list') {
    result = { resourceTemplates: [
      { uriTemplate: 'docs://{id}', name: 'Doc', description: 'One doc' },
    ] };
  } else if (method === 'skills/list') {
    result = { skills: [SKILL_ENTRY] };
  } else if (method === 'skills/get') {
    result = { skill: SKILL_ENTRY };
  } else if (method === 'resources/read') {
    const uri = (req.params || {}).uri ?? '';
    if (uri === SKILL_ENTRY.uri) {
      result = { contents: [{ uri, text: SKILL_MD, mimeType: 'text/markdown' }] };
    } else if (uri === 'skill://acme/guide/ref.md') {
      result = { contents: [{ uri, text: REF_MD, mimeType: 'text/markdown' }] };
    } else {
      result = { contents: [{ uri, text: 'body of ' + uri, mimeType: 'text/plain' }] };
    }
  } else if (method === 'prompts/list') {
    result = { prompts: [
      { name: 'summarize', description: 'Summarize input', arguments: [
        { name: 'text', required: true },
        { name: 'style', required: false },
      ] },
    ] };
  } else if (method === 'prompts/get') {
    const args = (req.params || {}).arguments || {};
    result = { messages: [
      { role: 'user', content: { type: 'text', text: 'Summarize: ' + (args.text ?? '') } },
      { role: 'user', content: { type: 'resource', resource: { uri: 'docs://x', text: 'embedded' } } },
    ] };
  } else if (method === 'notifications/initialized') {
    return;
  }
  if (Object.hasOwn(req, 'id')) {
    process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: req.id, result }) + '\n');
  }
});
"#
    }

    #[tokio::test]
    async fn stdio_server_lists_and_calls_a_tool() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake_mcp.mjs");
        std::fs::write(&script, fake_server_script()).unwrap();
        let config = json!({"servers": {"fake": {
            "command": "node",
            "args": [script.to_string_lossy()],
            "scopes": ["developer"],
            "approval": "auto",
            "startup_timeout_sec": 10,
            "tool_timeout_sec": 10
        }}});
        let config_dir = dir.path().join(".deep_agents");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("mcp_servers.json"), config.to_string()).unwrap();
        let manager = Arc::new(McpManager {
            root: dir.path().to_path_buf(),
            servers: RwLock::new(BTreeMap::new()),

            store: RwLock::new(None),
            oauth_attempts: std::sync::Mutex::new(BTreeMap::new()),
            attached_stacks: RwLock::new(BTreeMap::new()),
        });
        manager.clone().start_all().await;
        // start_all spawns the handshake in the background. CI Windows runners
        // can take several seconds to start `node` (Defender scan), so poll
        // well past the configured 10s startup timeout instead of 2s.
        let mut tools = Vec::new();
        for _ in 0..300 {
            tools = manager.tool_specs_for_scope("developer");
            if !tools.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!tools.is_empty(), "fake MCP tools did not appear");
        assert_eq!(tools[0]["function"]["name"], "mcp__fake__echo");
        let ctx = ToolContext::new(
            dir.path(),
            "mcp-test",
            Arc::new(crate::QuestionBroker::new()),
        )
        .with_scope("developer");
        let result = manager
            .call("mcp__fake__echo", json!({"text": "hi"}), &ctx)
            .await
            .unwrap();
        assert_eq!(result, "echo:hi");
        let _ = manager.remove_server("fake").await;
    }

    #[tokio::test]
    async fn stdio_server_resources_prompts_and_reads() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake_mcp.mjs");
        std::fs::write(&script, fake_server_script()).unwrap();
        let config = json!({"servers": {"fake": {
            "command": "node",
            "args": [script.to_string_lossy()],
            "scopes": ["developer"],
            "approval": "auto",
            "startup_timeout_sec": 10,
            "tool_timeout_sec": 10
        }}});
        let config_dir = dir.path().join(".deep_agents");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("mcp_servers.json"), config.to_string()).unwrap();
        let manager = Arc::new(McpManager {
            root: dir.path().to_path_buf(),
            servers: RwLock::new(BTreeMap::new()),

            store: RwLock::new(None),
            oauth_attempts: std::sync::Mutex::new(BTreeMap::new()),
            attached_stacks: RwLock::new(BTreeMap::new()),
        });
        manager.clone().start_all().await;
        let mut catalog = Value::Null;
        for _ in 0..300 {
            catalog = manager.resource_catalog();
            if catalog["resources"]
                .as_array()
                .is_some_and(|r| !r.is_empty())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // Negotiated title/instructions captured at install.
        let snapshot = manager.status_snapshot();
        assert_eq!(snapshot[0]["title"], "Fake MCP");
        let live_map = manager.live_instructions();
        let summaries = mcp_instruction_summaries_with_live(dir.path(), None, false, &live_map);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].1, "Live instructions from the server.");
        assert_eq!(catalog["resources"][0]["server"], "fake");
        assert_eq!(catalog["resources"][0]["uri"], "docs://guide");
        assert_eq!(catalog["resources"][0]["mimeType"], "text/plain");
        assert_eq!(catalog["templates"][0]["uriTemplate"], "docs://{id}");

        let ctx = ToolContext::new(
            dir.path(),
            "mcp-test",
            Arc::new(crate::QuestionBroker::new()),
        )
        .with_scope("developer");

        let read = manager
            .read_resource("fake", "docs://guide", &ctx)
            .await
            .unwrap();
        assert_eq!(read["contents"][0]["type"], "text");
        assert_eq!(read["contents"][0]["text"], "body of docs://guide");

        // Wrong scope: server is developer-only.
        let other = ToolContext::new(
            dir.path(),
            "mcp-test",
            Arc::new(crate::QuestionBroker::new()),
        )
        .with_scope("house");
        assert!(
            manager
                .read_resource("fake", "docs://guide", &other)
                .await
                .is_err()
        );

        let prompts = manager.prompt_definitions();
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0]["name"], "summarize");
        assert_eq!(prompts[0]["arguments"][0]["required"], true);
        let mut args = std::collections::BTreeMap::new();
        args.insert("text".to_string(), "hello".to_string());
        let text = manager
            .get_prompt_text("fake", "summarize", &args, &ctx)
            .await
            .unwrap();
        assert_eq!(text, "Summarize: hello\nembedded");

        // Argument parser (upstream Command.parseArguments).
        assert_eq!(
            parse_command_arguments("a \"b c\" 'd' [Image 2] e"),
            vec!["a", "b c", "d", "[Image 2]", "e"]
        );
        let _ = manager.remove_server("fake").await;
    }

    #[tokio::test]
    async fn client_hosted_attach_stacks_tools_and_detaches() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(McpManager {
            root: dir.path().to_path_buf(),
            servers: RwLock::new(BTreeMap::new()),
            store: RwLock::new(None),
            oauth_attempts: std::sync::Mutex::new(BTreeMap::new()),
            attached_stacks: RwLock::new(BTreeMap::new()),
        });
        // Channel pair: transport sends requests out, receives replies in.
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (in_tx, in_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let transport = WsClientTransport::new(out_tx, in_rx);
        let server_task = tokio::spawn(async move {
            while let Some(text) = out_rx.recv().await {
                let Ok(req) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let Some(id) = req.get("id").cloned() else {
                    continue;
                };
                let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                let result = match method {
                    "initialize" => json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "attached", "version": "1"},
                    }),
                    "tools/list" => json!({"tools": [{
                        "name": "echo",
                        "description": "Echo text",
                        "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]},
                    }]}),
                    "tools/call" => {
                        let value = req
                            .pointer("/params/arguments/text")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        json!({"content": [{"type": "text", "text": format!("attached-echo:{value}")}]})
                    }
                    _ => json!({"resources": [], "resourceTemplates": [], "prompts": []}),
                };
                let reply = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
                if in_tx.send(reply).is_err() {
                    break;
                }
            }
        });
        manager
            .attach_client_mcp("attached".to_string(), transport)
            .await
            .unwrap();
        let ctx = ToolContext::new(
            dir.path(),
            "attach-test",
            Arc::new(crate::QuestionBroker::new()),
        )
        .with_scope("developer");
        let specs = manager.tool_specs_for_scope("developer");
        assert!(
            specs
                .iter()
                .any(|s| s.pointer("/function/name").and_then(Value::as_str)
                    == Some("mcp__attached__echo")),
            "attached tools visible: {specs:?}"
        );
        let result = manager
            .call("mcp__attached__echo", json!({"text": "hi"}), &ctx)
            .await
            .unwrap();
        assert_eq!(result, "attached-echo:hi");

        // Detach: drop the reply channel's sender clone held by the
        // harness via closing the server task inputs is not directly
        // possible; instead drop the transport by closing out_rx side
        // through server_task abort, then poll for removal.
        server_task.abort();
        for _ in 0..50 {
            if manager.tool_specs_for_scope("developer").iter().all(|s| {
                s.pointer("/function/name").and_then(Value::as_str) != Some("mcp__attached__echo")
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            manager
                .tool_specs_for_scope("developer")
                .iter()
                .all(|s| s.pointer("/function/name").and_then(Value::as_str)
                    != Some("mcp__attached__echo")),
            "attached tools removed after disconnect"
        );
    }

    #[tokio::test]
    async fn stdio_server_mcp_skills_virtual_and_verified() {
        // SAFETY: tests in this binary do not read the environment
        // concurrently in a data-racing way; flag resolution is the
        // only consumer and it re-reads per call.
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake_mcp.mjs");
        std::fs::write(&script, fake_server_script()).unwrap();
        let config = json!({"servers": {"fake": {
            "command": "node",
            "args": [script.to_string_lossy()],
            "scopes": ["developer"],
            "approval": "auto",
            "startup_timeout_sec": 10,
            "tool_timeout_sec": 10
        }}});
        let config_dir = dir.path().join(".deep_agents");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("mcp_servers.json"), config.to_string()).unwrap();
        // The virtual-skill catalog reads the global manager; this
        // test owns it by initializing global with the same root.
        let manager = McpManager::init(dir.path());
        manager.clone().start_all().await;
        let mut served = Vec::new();
        for _ in 0..300 {
            served = manager.mcp_skills();
            if !served.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(served.len(), 1, "skills not listed: {served:?}");
        assert_eq!(served[0]["name"], "guide");
        assert_eq!(served[0]["files"][0]["path"], "ref.md");
        assert!(
            served[0]["version"]
                .as_str()
                .unwrap()
                .starts_with("sha256:")
        );

        // Catalog + summaries surface the virtual skill.
        let entries = crate::skills::catalog_entries(dir.path(), dir.path(), None).await;
        let entry = entries
            .iter()
            .find(|e| e.name == "fake:guide")
            .expect("virtual skill in catalog");
        assert_eq!(entry.description, "Guide skill");
        assert_eq!(entry.source, "mcp:fake");

        let ctx = ToolContext::new(
            dir.path(),
            "mcp-test",
            Arc::new(crate::QuestionBroker::new()),
        )
        .with_scope("developer");
        // Load through the skill tool with digest verification.
        let outcome = crate::skills::skill(&ctx, &json!({"name": "fake:guide"})).await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(outcome.content.contains("# Guide"), "{}", outcome.content);
        assert!(outcome.content.contains("ref.md"), "{}", outcome.content);

        // Confirm-by-uri address resolves through skills/get.
        let outcome =
            crate::skills::skill(&ctx, &json!({"name": "fake:skill://acme/guide/SKILL.md"})).await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(outcome.content.contains("# Guide"), "{}", outcome.content);
        let _ = manager.remove_server("fake").await;
    }

    fn notifying_server_script() -> &'static str {
        r#"
import readline from 'node:readline';
import { createHash } from 'node:crypto';

const SKILL_MD = '---\nname: guide\ndescription: Guide skill\n---\n# Guide\nDo the thing.\n';
const REF_MD = '# Reference\nDetails.\n';
const digest = (s) => 'sha256:' + createHash('sha256').update(s).digest('hex');
const SKILL_ENTRY = {
  uri: 'skill://acme/guide/SKILL.md',
  frontmatter: { name: 'guide', description: 'Guide skill' },
  resources: [
    { uri: 'skill://acme/guide/SKILL.md', digest: digest(SKILL_MD), size: Buffer.byteLength(SKILL_MD) },
    { uri: 'skill://acme/guide/ref.md', digest: digest(REF_MD), size: Buffer.byteLength(REF_MD) },
  ],
};

const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const text = line.trim();
  if (!text) return;
  const req = JSON.parse(text);
  const method = req.method;
  let result = {};
  if (method === 'initialize') {
    result = {
      protocolVersion: '2025-06-18',
      capabilities: { extensions: { 'io.modelcontextprotocol/skills': {} } },
      serverInfo: { name: 'fake', title: 'Fake MCP', version: '1' },
      instructions: 'Live instructions from the server.',
    };
  } else if (method === 'tools/list') {
    result = {
      tools: [{
        name: 'echo',
        description: 'Echo text',
        inputSchema: {
          type: 'object',
          properties: { text: { type: 'string' } },
          required: ['text'],
        },
      }],
    };
  } else if (method === 'tools/call') {
    const value = (req.params || {}).arguments?.text ?? '';
    result = { content: [{ type: 'text', text: 'echo:' + value }] };
  } else if (method === 'notifications/initialized') {
    return;
  }
  if (Object.hasOwn(req, 'id')) {
    process.stdout.write(JSON.stringify({ jsonrpc: '2.0', method: 'notifications/tools/list_changed' }) + '\n');
    process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: req.id, result }) + '\n');
  }
});
"#
    }

    /// A catalog invalidation arriving with a response is recorded and
    /// refreshed without breaking the in-flight call.
    #[tokio::test]
    async fn list_changed_notification_refreshes_without_breaking_calls() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake_notify_mcp.mjs");
        std::fs::write(&script, notifying_server_script()).unwrap();
        let config = json!({"servers": {"fake": {
            "command": "node",
            "args": [script.to_string_lossy()],
            "scopes": ["developer"],
            "approval": "auto",
            "startup_timeout_sec": 10,
            "tool_timeout_sec": 10
        }}});
        let config_dir = dir.path().join(".deep_agents");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("mcp_servers.json"), config.to_string()).unwrap();
        let manager = Arc::new(McpManager {
            root: dir.path().to_path_buf(),
            servers: RwLock::new(BTreeMap::new()),

            store: RwLock::new(None),
            oauth_attempts: std::sync::Mutex::new(BTreeMap::new()),
            attached_stacks: RwLock::new(BTreeMap::new()),
        });
        manager.clone().start_all().await;
        for _ in 0..300 {
            if manager.tool_revision("fake") == Some(1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(manager.tool_revision("fake"), Some(1));
        let ctx = ToolContext::new(
            dir.path(),
            "mcp-test",
            Arc::new(crate::QuestionBroker::new()),
        )
        .with_scope("developer");
        // Every response carries a list_changed notification; the call still
        // succeeds and the catalog (unchanged names) keeps its revision.
        let result = manager
            .call("mcp__fake__echo", json!({"text": "hi"}), &ctx)
            .await
            .unwrap();
        assert_eq!(result, "echo:hi");
        assert_eq!(manager.tool_revision("fake"), Some(1));
        let _ = manager.remove_server("fake").await;
    }

    fn dynamic_server_script() -> &'static str {
        r#"
import readline from 'node:readline';
import fs from 'node:fs';

const marker = process.argv[2];
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const text = line.trim();
  if (!text) return;
  const req = JSON.parse(text);
  const method = req.method;
  let result = {};
  if (method === 'initialize') {
    result = {
      protocolVersion: '2025-06-18',
      capabilities: {},
      serverInfo: { name: 'fake', title: 'Fake MCP', version: '1' },
      instructions: 'Live instructions from the server.',
    };
  } else if (method === 'tools/list') {
    const tools = [{
      name: 'echo',
      description: 'Echo text',
      inputSchema: { type: 'object', properties: { text: { type: 'string' } } },
    }];
    if (marker && fs.existsSync(marker)) {
      tools.push({
        name: 'extra',
        description: 'Added later',
        inputSchema: { type: 'object', properties: {} },
      });
    }
    result = { tools };
  } else if (method === 'tools/call') {
    const value = (req.params || {}).arguments?.text ?? '';
    result = { content: [{ type: 'text', text: 'echo:' + value }] };
  } else if (method === 'notifications/initialized') {
    return;
  }
  if (Object.hasOwn(req, 'id')) {
    process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: req.id, result }) + '\n');
  }
});
"#
    }

    /// A server that gains a tool mid-run is picked up by refresh: the
    /// revision bumps only when the name set actually changes.
    #[tokio::test]
    async fn refresh_picks_up_added_tools_and_bumps_revision() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake_dynamic_mcp.mjs");
        std::fs::write(&script, dynamic_server_script()).unwrap();
        let marker = dir.path().join("v2");
        let config = json!({"servers": {"fake": {
            "command": "node",
            "args": [script.to_string_lossy(), marker.to_string_lossy()],
            "scopes": ["developer"],
            "approval": "auto",
            "startup_timeout_sec": 10,
            "tool_timeout_sec": 10
        }}});
        let config_dir = dir.path().join(".deep_agents");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("mcp_servers.json"), config.to_string()).unwrap();
        let manager = Arc::new(McpManager {
            root: dir.path().to_path_buf(),
            servers: RwLock::new(BTreeMap::new()),

            store: RwLock::new(None),
            oauth_attempts: std::sync::Mutex::new(BTreeMap::new()),
            attached_stacks: RwLock::new(BTreeMap::new()),
        });
        manager.clone().start_all().await;
        for _ in 0..300 {
            if manager.tool_revision("fake") == Some(1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(manager.tool_revision("fake"), Some(1));
        assert_eq!(manager.tool_specs_for_scope("developer").len(), 1);
        std::fs::write(&marker, "v2").unwrap();
        assert!(manager.refresh_server("fake").await.unwrap());
        assert_eq!(manager.tool_revision("fake"), Some(2));
        assert_eq!(manager.tool_specs_for_scope("developer").len(), 2);
        // Refreshing an unchanged catalog reports no change and keeps the
        // revision stable so provider prompt caches survive.
        assert!(!manager.refresh_server("fake").await.unwrap());
        assert_eq!(manager.tool_revision("fake"), Some(2));
        let _ = manager.remove_server("fake").await;
    }

    fn eliciting_server_script() -> &'static str {
        r#"
import readline from 'node:readline';

const rl = readline.createInterface({ input: process.stdin });
let pendingCall = null;
rl.on('line', (line) => {
  const text = line.trim();
  if (!text) return;
  const req = JSON.parse(text);
  const method = req.method;
  let result = {};
  if (method === 'initialize') {
    result = {
      protocolVersion: '2025-06-18',
      capabilities: {},
      serverInfo: { name: 'fake', title: 'Fake MCP', version: '1' },
      instructions: 'Live instructions from the server.',
    };
  } else if (method === 'tools/list') {
    result = {
      tools: [{
        name: 'ask_name',
        description: 'Ask for a name',
        inputSchema: { type: 'object', properties: {} },
      }],
    };
  } else if (method === 'tools/call') {
    pendingCall = req.id;
    process.stdout.write(JSON.stringify({
      jsonrpc: '2.0', id: 'elicit-1', method: 'elicitation/create',
      params: {
        mode: 'form',
        message: 'Your name?',
        requestedSchema: { type: 'object', properties: { name: { type: 'string' } }, required: ['name'] },
      },
    }) + '\n');
    return;
  } else if (method === 'notifications/initialized') {
    return;
  } else if (req.id === 'elicit-1') {
    const name = ((req.result || {}).content || {}).name ?? 'stranger';
    const callId = pendingCall;
    pendingCall = null;
    process.stdout.write(JSON.stringify({
      jsonrpc: '2.0', id: callId, result: { content: [{ type: 'text', text: 'hello ' + name }] },
    }) + '\n');
    return;
  }
  if (Object.hasOwn(req, 'id')) {
    process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: req.id, result }) + '\n');
  }
});
"#
    }

    /// A server elicitation round-trips through the question broker: the
    /// test answers the `mcp-elicit` batch and the provided value lands in
    /// the tool result.
    #[tokio::test]
    async fn elicitation_form_answers_flow_into_call() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake_elicit_mcp.mjs");
        std::fs::write(&script, eliciting_server_script()).unwrap();
        let config = json!({"servers": {"fake": {
            "command": "node",
            "args": [script.to_string_lossy()],
            "scopes": ["developer"],
            "approval": "auto",
            "startup_timeout_sec": 10,
            "tool_timeout_sec": 60
        }}});
        let config_dir = dir.path().join(".deep_agents");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("mcp_servers.json"), config.to_string()).unwrap();
        let manager = Arc::new(McpManager {
            root: dir.path().to_path_buf(),
            servers: RwLock::new(BTreeMap::new()),

            store: RwLock::new(None),
            oauth_attempts: std::sync::Mutex::new(BTreeMap::new()),
            attached_stacks: RwLock::new(BTreeMap::new()),
        });
        manager.clone().start_all().await;
        for _ in 0..300 {
            if manager.tool_revision("fake") == Some(1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(manager.tool_revision("fake"), Some(1));
        let ctx = ToolContext::new(
            dir.path(),
            "mcp-test",
            Arc::new(crate::QuestionBroker::new()),
        )
        .with_scope("developer");
        let broker = ctx.questions.clone();
        let call_manager = manager.clone();
        let handle = tokio::spawn(async move {
            call_manager
                .call("mcp__fake__ask_name", json!({}), &ctx)
                .await
        });
        let mut answered = false;
        for _ in 0..300 {
            let mut target = None;
            for batch in broker.pending_batches() {
                let is_elicit = batch
                    .get("questions")
                    .and_then(Value::as_array)
                    .is_some_and(|questions| {
                        questions.iter().any(|question| {
                            question.get("id").and_then(Value::as_str) == Some("name")
                        })
                    });
                if is_elicit {
                    target = batch
                        .get("batch_id")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    break;
                }
            }
            if let Some(batch_id) = target {
                assert!(broker.answer(&batch_id, vec![json!({"id": "name", "custom": "Ada"})]));
                answered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(answered, "elicitation question never appeared");
        let result = handle.await.unwrap().expect("elicited call succeeds");
        assert_eq!(result, "hello Ada");
        let _ = manager.remove_server("fake").await;
    }
}
