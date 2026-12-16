use std::collections::{HashMap, HashSet, VecDeque};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path as FsPath, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::header::ORIGIN;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use chrono::Utc;
use futures_util::{Stream, StreamExt, stream};
use serde::Deserialize;
use serde_json::{Value, json};
use stark_config::{AgentFile, ConfigStore, EffectiveAgent};
use stark_contract::{AppState, Delivery, RunCommand, RunInput, ServerEvent};
use stark_core::{
    AgentRegistry, RunContext, agent_access_for, preview_system_prompt, resolve_definition,
    run_agent, validate_definition,
};
use stark_orchestration::{
    AdmissionReceipt, ClaimError, CommandClaim, FileCommandLedger, RunClaim, RunManager,
    RunSupervisor,
};
use stark_providers::{ChatMessage, ImagePart, Provider, ProviderConfig, ProviderSession};
use stark_store::{
    AgentRecord, AgentStore, CanvasStore, ChatStore, GroupStore, ScheduleRecord, ScheduleStore,
    WorkspaceRegistry, parse_schedule_time, schedule_json,
};
use stark_tools::{Checkpoint, QuestionBroker, evaluate_acceptance};
use tokio::sync::{broadcast, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tower_http::cors::CorsLayer;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;
use uuid::Uuid;

mod aliases;
mod browser_tunnel;
mod client_mcp;
mod cloud;
mod data_transfer;
mod durable_agents;
mod event_feed;
mod fs_routes;
mod group_runner;
mod harness_lock;
mod inbox_loop;
mod machines;
mod npm_cache;
mod pairing;
mod permissions;
mod projects;
mod pty_daemon;
mod push_watcher;
mod revert;
mod schedule_runner;
mod screen_routes;
mod session_prompt;
mod space_store;
mod vcs;
mod voice;
mod watches;
use durable_agents::agent_loop;
use group_runner::group_loop;
use inbox_loop::inbox_loop;
use pairing::PairingStore;
use schedule_runner::schedule_loop;

type SseStream = Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>>;

/// OpenCode V2's live EventFeed subscriber capacity.
const SSE_SUBSCRIBER_CAPACITY: usize = 4096;
/// Internal run broadcast capacity. The live bridge turns overflow into a
/// closed stream instead of silently dropping frames.
const RUN_EVENT_CAPACITY: usize = 4096;
const SSE_HEARTBEAT: Duration = Duration::from_secs(15);

type RegistryCache = Arc<Mutex<Option<(u64, Arc<AgentRegistry>)>>>;

/// Single-use PTY connect tickets (upstream `PtyTicket` cache: TTL
/// 60s, capacity 10_000). Stored target is `{kind}:{ptyID}` like
/// upstream's `pty:{id}`/`mcp:{name}` discriminator, so a ticket
/// minted for one connect service cannot be presented at the other.
/// `consume` mirrors `Cache.invalidateWhen`: the entry is removed
/// only when the scope predicate matches (a wrong-scope presentation
/// does not burn the ticket); expired matching entries are dropped.
#[derive(Default)]
struct PtyTickets {
    map: Mutex<std::collections::HashMap<String, (String, std::time::Instant)>>,
}

const PTY_TICKET_TTL: Duration = Duration::from_secs(60);
const PTY_TICKET_CAPACITY: usize = 10_000;
const PTY_TICKET_KIND_EPHEMERAL: &str = "pty";
const PTY_TICKET_KIND_PERSISTENT: &str = "persistent-pty";

impl PtyTickets {
    fn issue_for(&self, kind: &str, pty_id: &str) -> String {
        let ticket = format!("ptyt_{}", uuid::Uuid::new_v4().simple());
        let mut map = self.map.lock().unwrap_or_else(|poison| poison.into_inner());
        if map.len() >= PTY_TICKET_CAPACITY {
            let now = std::time::Instant::now();
            map.retain(|_, (_, expiry)| *expiry > now);
        }
        map.insert(
            ticket.clone(),
            (
                format!("{kind}:{pty_id}"),
                std::time::Instant::now() + PTY_TICKET_TTL,
            ),
        );
        ticket
    }

    fn consume_for(&self, kind: &str, ticket: &str, pty_id: &str) -> bool {
        let target = format!("{kind}:{pty_id}");
        let mut map = self.map.lock().unwrap_or_else(|poison| poison.into_inner());
        match map.get(ticket) {
            Some((stored, expiry)) if *stored == target => {
                let live = *expiry > std::time::Instant::now();
                map.remove(ticket);
                live
            }
            _ => false,
        }
    }
}

/// Upstream `singleSearchParam`: a query param is present only when
/// it appears exactly once with a non-empty value (absent, empty, or
/// duplicated all count as undefined).
fn single_search_param(query: Option<&str>, key: &str) -> Option<String> {
    let query = query?;
    let mut found: Option<String> = None;
    for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if name == key {
            if found.is_some() {
                return None;
            }
            found = Some(value.into_owned());
        }
    }
    found.filter(|value| !value.is_empty())
}

/// Upstream PTY connect cursor parse: JS `Number()` followed by
/// `Number.isSafeInteger` and `>= -1` (hex/binary/octal literals,
/// exponents, surrounding whitespace; beyond 2^53-1 is undefined).
fn parse_pty_cursor(raw: &str) -> Option<i64> {
    const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
    let text = raw.trim();
    if text.is_empty() {
        return Some(0);
    }
    let unsigned_radix = |digits: &str, radix: u32| -> Option<i64> {
        let value = u64::from_str_radix(digits, radix).ok()?;
        ((value as f64) <= MAX_SAFE).then_some(value as i64)
    };
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        return unsigned_radix(hex, 16);
    }
    if let Some(bin) = text.strip_prefix("0b").or_else(|| text.strip_prefix("0B")) {
        return unsigned_radix(bin, 2);
    }
    if let Some(oct) = text.strip_prefix("0o").or_else(|| text.strip_prefix("0O")) {
        return unsigned_radix(oct, 8);
    }
    let number: f64 = text.parse().ok()?;
    if number.is_finite() && number.fract() == 0.0 && (-1.0..=MAX_SAFE).contains(&number) {
        Some(number as i64)
    } else {
        None
    }
}

/// Whether `path` is a PTY websocket connect route (ephemeral or
/// persistent), for the ticket bypass in `auth_middleware`.
fn is_pty_connect_path(path: &str) -> bool {
    fn shaped(prefix: &str, path: &str) -> bool {
        path.strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix("/connect"))
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
    }
    shaped("/api/pty/", path) || shaped("/api/experimental/persistent-pty/", path)
}

fn persistent_pty_service(
    harness_root: &std::path::Path,
) -> Arc<stark_tools::persistent_pty::PersistentPtyService> {
    let root = harness_root.join(".deep_agents").join("pty");
    // Restart adoption: a handoff prepared before the last shutdown is
    // persisted beside the daemon runtime dir; claim it on first
    // connect (upstream client-driven handoff; the daemon stops when
    // its owner vanishes without a ticket, so this file is the only
    // restart-survival path for terminal sessions).
    if let Ok(text) = std::fs::read_to_string(root.join("handoff.json"))
        && let Ok(handoff) = serde_json::from_str::<stark_tools::persistent_pty::Handoff>(&text)
        && handoff.expires_at > stark_tools::persistent_pty::unix_now_ms()
    {
        return Arc::new(
            stark_tools::persistent_pty::PersistentPtyService::with_handoff(root, handoff),
        );
    }
    Arc::new(stark_tools::persistent_pty::PersistentPtyService::new(root))
}

fn persist_pty_handoff(
    harness_root: &std::path::Path,
    handoff: &stark_tools::persistent_pty::Handoff,
) {
    let root = harness_root.join(".deep_agents").join("pty");
    let _ = std::fs::create_dir_all(&root);
    let _ = std::fs::write(
        root.join("handoff.json"),
        serde_json::to_string(handoff).unwrap_or_default(),
    );
}

#[derive(Clone)]
struct ServerState {
    store: ChatStore,
    provider: Provider,
    /// Declarative provider + agent config (hot-reloaded from disk).
    config: Arc<ConfigStore>,
    /// One client per configured provider, so agents can run on different
    /// gateways in the same process.
    providers: Arc<HashMap<String, Provider>>,
    /// Last `/models` auth/connectivity error per provider (empty = healthy).
    provider_health: Arc<Mutex<HashMap<String, String>>>,
    questions: Arc<QuestionBroker>,
    runs: Arc<RunManager>,
    /// UI terminal sessions (upstream Pty service).
    ptys: Arc<stark_tools::pty::PtyManager>,
    /// Durable shell commands (upstream Shell service).
    shells: Arc<stark_tools::shell::ShellManager>,
    /// Persistent PTY terminals + connect tickets (upstream
    /// PersistentPty service).
    persistent_ptys: Arc<stark_tools::persistent_pty::PersistentPtyService>,
    pty_tickets: Arc<PtyTickets>,
    /// Registry snapshot keyed by `ConfigStore::revision()`.
    registry_cache: RegistryCache,
    registry: WorkspaceRegistry,
    groups: GroupStore,
    pairing: Arc<PairingStore>,
    ui_state_path: PathBuf,
    harness_root: PathBuf,
    voice: Option<Arc<voice::VoiceRuntime>>,
    /// Revisioned KV spaces (upstream SpaceStore; streams keyed by chat id).
    spaces: Arc<space_store::SpaceStore>,
    /// Global `/api/event` feed (upstream EventFeed).
    event_feed: Arc<event_feed::EventFeed>,
    /// Canonical permission service (upstream Permission.Service).
    permissions: Arc<stark_core::PermissionService>,
    /// Canonical form service (upstream Form.Service).
    forms: Arc<stark_core::FormService>,
}

#[derive(Clone)]
struct RunTarget {
    chat_id: String,
    workspace_id: String,
    workspace: PathBuf,
    scope: String,
    role: Option<String>,
    model: String,
    temperature: f64,
    depth: u32,
    agent_id: Option<String>,
    /// Resolved provider/model/effort/tools for this run.
    effective: Arc<EffectiveAgent>,
}

impl ServerState {
    /// Pick a different configured provider with a usable key and model. The
    /// explicit `STARK_FALLBACK_PROVIDER` wins; otherwise the first healthy
    /// other provider in `providers.json` order is used.
    fn fallback_config(&self, effective: &EffectiveAgent) -> Option<ProviderConfig> {
        let preferred = std::env::var("STARK_FALLBACK_PROVIDER")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty());
        let candidates = self.config.provider_summaries();
        let chosen = candidates
            .iter()
            .find(|provider| {
                preferred
                    .as_deref()
                    .is_some_and(|wanted| provider.id.eq_ignore_ascii_case(wanted))
                    && !provider.id.eq_ignore_ascii_case(&effective.provider)
                    && provider.has_key
                    && !provider.models.is_empty()
            })
            .or_else(|| {
                candidates.iter().find(|provider| {
                    !provider.id.eq_ignore_ascii_case(&effective.provider)
                        && provider.has_key
                        && !provider.models.is_empty()
                })
            })?;
        let requested = if chosen.default_model.trim().is_empty() {
            chosen.models.first()?.id.clone()
        } else {
            chosen.default_model.clone()
        };
        let model = self
            .config
            .resolve_model(&chosen.id, &requested)
            .map(|(_, model)| model)
            .unwrap_or(requested);
        Some(ProviderConfig {
            mode: chosen.id.clone(),
            base_url: chosen.base_url.clone(),
            api_key: self.config.resolve_key(&chosen.id),
            model,
        })
    }

    fn attach_fallback(&self, provider: Provider, effective: &EffectiveAgent) -> Provider {
        match self.fallback_config(effective) {
            Some(config) => provider.with_fallback(config),
            None => provider,
        }
    }

    /// Client for the provider an agent resolved to. Falls back to the active
    /// provider only if the registry entry is missing.
    fn provider_for(&self, effective: &EffectiveAgent) -> Provider {
        if let Some(provider) = self.providers.get(&effective.provider) {
            let resolved = self.config.resolve_key(&effective.provider);
            let current = provider.config();
            // An empty resolution means the env var is unset; keep the key the
            // provider was built with instead of blanking a working client.
            let key = if resolved.is_empty() {
                current.api_key.clone()
            } else {
                resolved
            };
            let stale = !current.base_url.eq_ignore_ascii_case(&effective.base_url)
                || current.api_key != key
                || !current.mode.eq_ignore_ascii_case(&effective.provider);
            if !stale && current.model.eq_ignore_ascii_case(&effective.model) {
                return self
                    .attach_fallback(provider.clone(), effective)
                    .with_freeform(effective.freeform.clone());
            }
            // Hot reload: rebuild the client with the edited base/key/model.
            let mut config = current.clone();
            config.mode = effective.provider.clone();
            config.base_url = effective.base_url.clone();
            config.api_key = key;
            config.model = effective.model.clone();
            let rebuilt = Provider::new(config).unwrap_or_else(|error| {
                tracing::warn!(
                    "provider '{}' could not apply the edited config: {error}",
                    effective.provider
                );
                provider.clone()
            });
            return self
                .attach_fallback(rebuilt, effective)
                .with_freeform(effective.freeform.clone());
        }
        // A provider added to providers.json after startup is not in the
        // prebuilt map yet. Build it on demand so hot-reload covers new
        // gateways, not just edits to existing ones.
        let built = Provider::new(ProviderConfig {
            mode: effective.provider.clone(),
            base_url: effective.base_url.clone(),
            api_key: self.config.resolve_key(&effective.provider),
            model: effective.model.clone(),
        })
        .unwrap_or_else(|error| {
            tracing::warn!(
                "provider '{}' could not be built on demand: {error}",
                effective.provider
            );
            self.provider.clone()
        });
        self.attach_fallback(built, effective)
            .with_freeform(effective.freeform.clone())
    }
}

/// Resolve an agent's configuration, falling back to the built-in defaults when
/// a user-edited agent file is invalid. A broken file must not brick a chat.
fn agent_registry(state: &ServerState) -> Arc<AgentRegistry> {
    let revision = state.config.revision();
    if let Ok(cache) = state.registry_cache.lock()
        && let Some((cached_revision, registry)) = cache.as_ref()
        && *cached_revision == revision
    {
        return registry.clone();
    }
    let registry = Arc::new(AgentRegistry::load(&state.config, &state.harness_root));
    if let Ok(mut cache) = state.registry_cache.lock() {
        *cache = Some((revision, registry.clone()));
    }
    registry
}

fn route_agent(
    registry: &AgentRegistry,
    workspace: &FsPath,
    harness_root: &FsPath,
    bound_agent: Option<&str>,
    warning: &mut Option<String>,
) -> EffectiveAgent {
    let decision = registry.route_decision(workspace, harness_root, bound_agent);
    if let Some(message) = &decision.warning {
        tracing::warn!(
            workspace = %workspace.display(),
            "agent routing ambiguity: {message}"
        );
        *warning = Some(message.clone());
    }
    decision.agent
}

/// The harness project (`ws-harness`) is the Main room and belongs to the
/// Orchestrator. Older clients persisted a built-in `general` agent on Main
/// chats; repair that on the next run without touching custom agents or an
/// explicit pick.
fn prefer_orchestrator_for_main(
    registry: &AgentRegistry,
    workspace_id: &str,
    explicit_agent: bool,
    is_root: bool,
    agent: EffectiveAgent,
) -> EffectiveAgent {
    if is_root
        && !explicit_agent
        && stark_store::canonical_workspace_id(workspace_id) == stark_store::HARNESS_WORKSPACE_ID
        && agent.builtin
        && agent.key.eq_ignore_ascii_case("general")
        && let Some(orchestrator) = registry.get("orchestrator").cloned()
    {
        return orchestrator;
    }
    agent
}

/// Case-stable key for explicit workspace → agent pins.
fn workspace_binding_key(path: &FsPath) -> String {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut key = path.to_string_lossy().replace('\\', "/");
    while key.len() > 1 && key.ends_with('/') {
        key.pop();
    }
    if cfg!(windows) {
        key = key.to_ascii_lowercase();
    }
    key
}

fn effective_for(state: &ServerState, scope: &str, tier: &str) -> Arc<EffectiveAgent> {
    let registry = agent_registry(state);
    if let Some(agent) = registry.get(scope) {
        return Arc::new(agent.clone());
    }
    tracing::warn!("agent '{scope}' is not in the registry; using built-in defaults");
    Arc::new(
        state
            .config
            .effective(scope, tier)
            .or_else(|_| state.config.effective("__default__", tier))
            .unwrap_or_else(|_| stark_config::builtin_effective(tier)),
    )
}

fn legacy_env_names() -> Vec<&'static str> {
    [
        "STARK_PROVIDER",
        "STARK_PROVIDER_BASE",
        "STARK_MODEL",
        "STARK_API_KEY",
    ]
    .into_iter()
    .filter(|name| std::env::var(name).is_ok())
    .collect()
}

fn build_provider_map(config: &ConfigStore) -> HashMap<String, Provider> {
    let mut providers = HashMap::new();
    for summary in config.provider_summaries() {
        let id = summary.id.clone();
        let requested = if summary.default_model.trim().is_empty() {
            summary
                .models
                .first()
                .map(|model| model.id.clone())
                .unwrap_or_default()
        } else {
            summary.default_model.clone()
        };
        let model = config
            .resolve_model(&id, &requested)
            .map(|(_, model)| model)
            .unwrap_or_else(|_| requested.clone());
        let provider_config = ProviderConfig {
            mode: id.clone(),
            base_url: summary.base_url.clone(),
            api_key: config.resolve_key(&id),
            model,
        };
        match Provider::new(provider_config) {
            Ok(provider) => {
                providers.insert(id, provider);
            }
            Err(error) => tracing::warn!("provider '{id}' could not be initialized: {error}"),
        }
    }
    providers
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Detached persistent-PTY daemon mode (`stark-server pty-daemon
    // --runtime-dir <root> --name <id>`): owns terminal sessions across
    // server restarts (upstream persistent-pty daemon).
    if std::env::args().any(|arg| arg == "pty-daemon") {
        let args: Vec<String> = std::env::args().skip(1).collect();
        // daemon_main builds its own runtime; run it off this thread so
        // starting it inside #[tokio::main] cannot nest runtimes.
        let code = std::thread::spawn(move || pty_daemon::daemon_main(&args))
            .join()
            .unwrap_or(1);
        std::process::exit(code);
    }
    let _ = tracing_log::LogTracer::init();
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "stark_server=info,tower_http=info".into()),
        )
        .finish();
    let _ = tracing::subscriber::set_global_default(subscriber);

    // Fail-closed: the launcher always sets STARK_HARNESS_ROOT (persisted
    // `D:\StarkData` by default). Falling back to the launch cwd would silently
    // mix workspaces with harness data and read the wrong `.env`.
    let harness_root = match std::env::var("STARK_HARNESS_ROOT") {
        Ok(raw) if !raw.trim().is_empty() => PathBuf::from(raw.trim()),
        _ => {
            return Err(anyhow::anyhow!(
                "STARK_HARNESS_ROOT is not set. Launch via the Stark desktop app (it sets the persisted harness root) or set it explicitly."
            ));
        }
    };
    std::fs::create_dir_all(&harness_root).map_err(|error| {
        anyhow::anyhow!(
            "harness root {} unavailable: {error}. Pick a writable folder.",
            harness_root.display()
        )
    })?;
    // One server owns a harness root. The advisory lock is released by the OS
    // on exit or crash, so it never becomes a permanent stale lock.
    let harness_guard = harness_lock::HarnessLock::acquire(&harness_root)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    tracing::info!("harness lock: {}", harness_guard.path().display());
    // Keys come ONLY from <harness_root>/.env. Never load the process cwd
    // .env: that file belongs to a workspace the agent can edit, and must
    // never supply provider keys.
    let app_env = harness_root.join(".env");
    if app_env.is_file() {
        let _ = dotenvy::from_path(&app_env);
    }
    // Load the Starlark execution policy. A missing or invalid file keeps the
    // built-in destructive-command rules; it never disables the policy.
    let policy = stark_policy::configure(&harness_root);
    match (&policy.path, &policy.error) {
        (Some(path), Some(error)) => {
            tracing::warn!("exec policy {} failed to load: {error}", path.display());
        }
        (Some(path), None) if policy.loaded => tracing::info!(
            "exec policy: {} ({} command rules, {} network rules, {} host executables)",
            path.display(),
            policy.rules,
            policy.network_rules,
            policy.host_executables
        ),
        _ => tracing::info!(
            "exec policy: built-in defaults ({} command rules)",
            policy.rules
        ),
    }
    // Children always get proxy variables; when network is off the proxy
    // denies every destination. Set STARK_NETWORK_PROXY=off only for
    // debugging on a machine with external OS isolation.
    let proxy_disabled = std::env::var("STARK_NETWORK_PROXY")
        .ok()
        .is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "off" | "0" | "false" | "none"
            )
        });
    if proxy_disabled {
        tracing::warn!(
            "network proxy disabled by STARK_NETWORK_PROXY; child egress policy is advisory only"
        );
    } else {
        match stark_sandbox::netproxy::start_background("127.0.0.1:0").await {
            Ok(url) => tracing::info!(
                "network proxy: {url} (network {}, local destinations {})",
                if stark_sandbox::network_enabled() {
                    "enabled"
                } else {
                    "disabled"
                },
                if std::env::var("STARK_NETWORK_ALLOW_LOCAL")
                    .ok()
                    .is_some_and(|value| {
                        matches!(
                            value.trim().to_ascii_lowercase().as_str(),
                            "on" | "1" | "true" | "yes"
                        )
                    })
                {
                    "allowed"
                } else {
                    "blocked"
                }
            ),
            Err(error) => tracing::warn!(
                "network proxy failed to start: {error}; child egress policy is advisory only"
            ),
        }
    }
    // Provider/base/model come from `.deep_agents/config/providers.json`.
    // Environment variables only supply keys (referenced by `key_env`).
    let config = Arc::new(ConfigStore::open(&harness_root));
    for issue in config.issues() {
        tracing::warn!("config: {issue}");
    }
    let providers = Arc::new(build_provider_map(&config));
    let active_id = config.active_provider();
    let provider = providers
        .get(&active_id)
        .cloned()
        .or_else(|| providers.values().next().cloned())
        .unwrap_or(Provider::new(ProviderConfig::from_env())?);
    if !provider.config().has_key() {
        tracing::warn!(
            "no API key found for provider '{active_id}' (checked {:?}); set it in the environment",
            provider.config().mode
        );
    }
    tracing::info!(
        "provider: {active_id} · {} · model={}",
        provider.config().base_url,
        provider.config().model
    );
    tracing::info!("{}", stark_tools::sandbox_status(&harness_root));
    if stark_sandbox::strict() && !stark_sandbox::enforced() {
        tracing::error!(
            "STARK_SANDBOX_STRICT is set but no filesystem sandbox backend is enforcing; shell commands will be refused"
        );
    }
    // One cancellation token stops every long-lived background loop. Tasks
    // that only sleep are tracked so shutdown can abort them after the grace
    // period instead of leaving a writer alive behind a closed pool.
    let shutdown = CancellationToken::new();
    let mut background: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    // Learn the real context window per model from every configured provider
    // instead of guessing. Best-effort.
    let provider_health = Arc::new(Mutex::new(HashMap::new()));
    {
        let config = config.clone();
        let health = provider_health.clone();
        let shutdown = shutdown.clone();
        background.push(tokio::spawn(async move {
            loop {
                let mut learned = 0;
                // Rebuild from the live config so a key selected in the
                // provider panel (or a key file edit) is the one probed.
                for (id, provider) in build_provider_map(&config) {
                    // Unconfigured providers have no key; probing them only
                    // produces a 401 at every boot and tells us nothing.
                    if !provider.config().has_key() {
                        continue;
                    }
                    match provider.refresh_model_contexts().await {
                        Ok(count) => {
                            learned += count;
                            if let Ok(mut health) = health.lock() {
                                health.remove(&id);
                            }
                        }
                        Err(error) => {
                            tracing::warn!("provider '{id}' model check failed: {error}");
                            if let Ok(mut health) = health.lock() {
                                health.insert(id.clone(), error.to_string());
                            }
                        }
                    }
                }
                if learned > 0 {
                    tracing::info!("learned context windows for {learned} model(s)");
                }
                if !sleep_or_shutdown(std::time::Duration::from_secs(6 * 3600), &shutdown).await {
                    break;
                }
            }
        }));
    }
    // A staged import replaces files before the store opens; afterwards the
    // chat rows still carry the old absolute workspace prefix, so rebase them.
    let pending_import = data_transfer::apply_pending_import(&harness_root);
    let store = ChatStore::open(&harness_root).await?;
    if let Some((from_root, to_root)) = pending_import {
        match store.rebase_workspace_paths(&from_root, &to_root).await {
            Ok(changed) => tracing::info!(
                "import applied: rebased {changed} workspace path(s) from {} to {}",
                from_root.display(),
                to_root.display()
            ),
            Err(error) => tracing::warn!("import applied but path rebase failed: {error}"),
        }
    }
    let voice = stark_voice::resolve_models_dir(&harness_root).map(|dir| {
        tracing::info!("voice models: {}", dir.display());
        Arc::new(voice::VoiceRuntime::new(dir))
    });
    if voice.is_none() {
        tracing::warn!("no voice models directory found; voice/TTS endpoints will return 503");
    }
    let mcp_manager = stark_tools::init_mcp(&harness_root);
    // Bounded, silent cleanup of harness-generated files (spilled tool output,
    // rewind snapshots in every workspace, orphan import staging). Runs off
    // the boot path and repeats hourly. Nothing model-visible.
    {
        let sweeper_root = harness_root.clone();
        let shutdown = shutdown.clone();
        background.push(tokio::spawn(async move {
            let policy = stark_tools::RetentionPolicy::from_env();
            let mut low_disk = false;
            loop {
                let root = sweeper_root.clone();
                let (report, free) = tokio::task::spawn_blocking(move || {
                    let registry = WorkspaceRegistry::new(&root);
                    let mut workspaces: Vec<PathBuf> = registry
                        .list()
                        .into_iter()
                        .map(|record| PathBuf::from(record.path))
                        .filter(|path| path.is_dir())
                        .collect();
                    // Worktree agents checkpoint into the worktree, which is
                    // not a registered workspace. Sweep live worktrees too;
                    // settled ones are removed by worktree GC.
                    let worktrees = root.join(".deep_agents").join("worktrees");
                    if let Ok(entries) = std::fs::read_dir(worktrees) {
                        for entry in entries.flatten() {
                            let path = entry.path();
                            if path.is_dir() {
                                workspaces.push(path);
                            }
                        }
                    }
                    let report = stark_tools::sweep_harness(&root, &workspaces, &policy);
                    (report, stark_tools::free_bytes(&root))
                })
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!("retention sweep failed: {error}");
                    (stark_tools::RetentionReport::default(), None)
                });
                if !report.is_empty() {
                    tracing::info!(
                        "retention: removed {} scratch files ({:.1} MB), {} snapshot runs ({:.1} MB), {} imports",
                        report.scratch_removed,
                        report.scratch_bytes as f64 / (1024.0 * 1024.0),
                        report.snapshot_runs_removed,
                        report.snapshot_bytes as f64 / (1024.0 * 1024.0),
                        report.imports_removed
                    );
                }
                match free {
                    Some(bytes) if bytes < 2 * 1024 * 1024 * 1024 => {
                        if !low_disk {
                            tracing::warn!(
                                "harness drive has only {:.1} GB free; builds and runs may fail",
                                bytes as f64 / (1024.0 * 1024.0 * 1024.0)
                            );
                            low_disk = true;
                        }
                    }
                    Some(_) if low_disk => {
                        tracing::info!("harness drive free space recovered");
                        low_disk = false;
                    }
                    _ => {}
                }
                if !sleep_or_shutdown(std::time::Duration::from_secs(3600), &shutdown).await {
                    break;
                }
            }
        }));
    }
    // The persistent-PTY daemon (shell pipes + terminals) spawns lazily
    // on first use via the transport; nothing to ensure at boot.
    let shells_manager = stark_tools::shell::ShellManager::for_harness(&harness_root).await;
    let command_ledger = FileCommandLedger::open_or_empty(
        harness_root
            .join(".deep_agents")
            .join("command_ledger.json"),
    );
    let spaces = space_store::SpaceStore::new(store.clone()).await;
    let event_feed = event_feed::EventFeed::new(spaces.clone());
    let (permissions, permission_rx) =
        permissions::build_permission_service(store.clone(), &harness_root);
    let (forms, forms_rx) = permissions::build_form_service();
    let state = ServerState {
        permissions,
        forms,
        spaces,
        event_feed,
        store,
        provider,
        config: config.clone(),
        providers: providers.clone(),
        provider_health: provider_health.clone(),
        questions: Arc::new(QuestionBroker::new()),
        runs: Arc::new(RunManager::from_env(Arc::new(command_ledger))),
        ptys: Arc::new(stark_tools::pty::PtyManager::new()),
        shells: shells_manager,
        persistent_ptys: persistent_pty_service(&harness_root),
        pty_tickets: Arc::default(),
        registry_cache: Arc::new(Mutex::new(None)),
        registry: WorkspaceRegistry::new(&harness_root),
        groups: GroupStore::default_root(),
        pairing: Arc::new(PairingStore::new(&harness_root)),
        ui_state_path: harness_root.join(".deep_agents").join("ui_state.json"),
        harness_root,
        voice,
    };
    // Plugin RPC host (upstream `rpc.call`): internal definitions
    // register at startup; changed events publish onto the owning
    // session's event bus as `rpc.<id>.<event>`.
    let _goal_rpc = stark_core::plugins::register_goal_rpc(state.store.clone());
    // Console hosted web search provider (registered when the
    // remote config selects it; harmless to always register).
    stark_store::websearch::register_console_provider(state.store.clone());
    // Server-hosted console_watch tools (specs registered only
    // while the flag is on; dispatch refuses otherwise).
    if stark_config::flags::enabled("console_watches") {
        let hook_state = state.clone();
        stark_core::set_shell_completed_hook(std::sync::Arc::new(
            move |chat_id: String, command: String, output: String, exit_code: i64| {
                let state = hook_state.clone();
                tokio::spawn(async move {
                    watches::after_shell_completed(&state, &chat_id, &command, &output, exit_code)
                        .await;
                });
            },
        ));
        let watch_state = state.clone();
        let specs: Vec<(String, Value)> = watches::watch_tool_specs()
            .into_iter()
            .map(|spec| {
                let name = spec["function"]["name"].as_str().unwrap_or("").to_string();
                (name, spec)
            })
            .collect();
        stark_core::register_server_tools(
            specs,
            std::sync::Arc::new(move |name: String, args: Value| {
                let state = watch_state.clone();
                Box::pin(async move {
                    // The run-loop RunContext is not reachable from
                    // the server handler; watch tools only need the
                    // chat id, which rides in args envelope set by
                    // core dispatch under `_chat_id`… core does not
                    // inject it, so the handler resolves via the
                    // thread-local set at dispatch time below.
                    let chat_id = args
                        .get("_chat_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let mut clean = args.clone();
                    if let Some(object) = clean.as_object_mut() {
                        object.remove("_chat_id");
                    }
                    let ctx = watch_run_context(&state, &chat_id).await;
                    watches::watch_tool(&state, &ctx, &name, &clean).await
                })
            }),
        );
    }
    mcp_manager.attach_store(state.store.clone());
    {
        let sink_state = state.clone();
        stark_core::plugins::set_rpc_event_sink(std::sync::Arc::new(move |event_type, payload| {
            if let Some(session_id) = payload.get("sessionID").and_then(Value::as_str)
                && !session_id.is_empty()
            {
                sink_state
                    .runs
                    .emit(session_id, ServerEvent::new(event_type, payload.clone()));
            }
        }));
    }
    let rewritten_origins = state.groups.canonicalize_origin_workspaces().await;
    if rewritten_origins > 0 {
        tracing::info!("canonicalized {rewritten_origins} group origin workspace(s)");
    }
    recover_command_admissions(&state).await;
    let codemode_state = state.clone();
    background.push(tokio::spawn(async move {
        deliver_code_mode_restart_notices(codemode_state).await;
    }));
    if stark_config::flags::enabled("sqlite_fts") {
        let fts_store = state.store.clone();
        background.push(tokio::spawn(async move {
            match fts_store.rebuild_search_index().await {
                Ok(count) => {
                    tracing::info!("session search index rebuilt ({count} sessions)")
                }
                Err(error) => tracing::warn!("session search index rebuild failed: {error}"),
            }
        }));
    }
    background.push(tokio::spawn(async {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(300)).await;
            stark_tools::WorkerManager::sweep_idle();
        }
    }));
    let scheduler_state = state.clone();
    let group_runner_state = state.clone();
    let canvas_state = state.clone();
    let agent_state = state.clone();
    let inbox_state = state.clone();
    background.push(tokio::spawn(async move {
        mcp_manager.start_all().await;
    }));
    // Daily chats.db backup (plus one at startup). Best-effort.
    {
        let backup_store = state.store.clone();
        let shutdown = shutdown.clone();
        background.push(tokio::spawn(async move {
            if let Err(error) = backup_store.backup_database().await {
                tracing::warn!("startup chats.db backup failed: {error}");
            }
            loop {
                if !sleep_or_shutdown(std::time::Duration::from_secs(24 * 3600), &shutdown).await {
                    break;
                }
                if let Err(error) = backup_store.backup_database().await {
                    tracing::warn!("daily chats.db backup failed: {error}");
                }
            }
        }));
    }
    // Daily portable snapshot (encrypted when STARK_SNAPSHOT_PASSPHRASE is
    // set). This is the backup that can be restored on another machine.
    {
        let snapshot_root = state.harness_root.clone();
        let snapshot_store = state.store.clone();
        let shutdown = shutdown.clone();
        background.push(tokio::spawn(async move {
            loop {
                match data_transfer::snapshot_once(&snapshot_root, &snapshot_store).await {
                    Ok(path) => tracing::info!("snapshot written: {}", path.display()),
                    Err(error) => tracing::warn!("snapshot failed: {error}"),
                }
                let hours = std::env::var("STARK_SNAPSHOT_HOURS")
                    .ok()
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .filter(|value| *value > 0)
                    .unwrap_or(24);
                if !sleep_or_shutdown(std::time::Duration::from_secs(hours * 3600), &shutdown).await
                {
                    break;
                }
            }
        }));
    }

    let app = Router::new()
        .route("/api/chats/{chat_id}/run", post(run_command_handler))
        .route("/api/chats/{chat_id}/events", get(chat_events_handler))
        .route("/api/chats/{chat_id}/log", get(chat_log_handler))
        .route("/api/abort", post(abort_handler))
        .route("/api/health", get(health_handler))
        .route("/api/audit", get(audit_handler))
        .route("/api/state", get(state_handler))
        .route("/api/history", get(history_handler))
        .route("/api/runs/active", get(active_handler))
        .route("/api/ask/pending", get(pending_handler))
        .route("/api/ask/answer", post(answer_handler))
        .route("/api/models", get(models_handler))
        .route(
            "/api/provider",
            get(provider_handler).post(set_provider_handler),
        )
        .route(
            "/api/provider/keys",
            get(provider_keys_handler).post(add_provider_key_handler),
        )
        .route(
            "/api/provider/keys/active",
            post(activate_provider_key_handler),
        )
        .route(
            "/api/provider/keys/{key_id}",
            delete(remove_provider_key_handler),
        )
        .route("/api/provider/usage", get(provider_usage_handler))
        .route(
            "/api/experimental/session/stats",
            get(session_stats_handler),
        )
        .route(
            "/api/session",
            get(session_list_handler).post(session_create_handler),
        )
        .route("/api/session/active", get(session_active_handler))
        .route(
            "/api/session/{session_id}",
            get(session_get_handler)
                .delete(session_remove_handler)
                .patch(session_update_handler),
        )
        .route("/api/session/{session_id}/fork", post(session_fork_handler))
        .route(
            "/api/session/{session_id}/message",
            get(session_messages_handler),
        )
        .route(
            "/api/session/{session_id}/message/{message_id}",
            get(session_message_get_handler),
        )
        .route(
            "/api/session/{session_id}/context",
            get(session_context_handler),
        )
        .route(
            "/api/session/{session_id}/generate",
            post(session_generate_handler),
        )
        .route(
            "/api/experimental/session/{session_id}/log",
            get(session_log_handler),
        )
        .route(
            "/api/session/{session_id}/revert/stage",
            post(revert_stage_handler),
        )
        .route(
            "/api/session/{session_id}/revert",
            axum::routing::delete(revert_clear_handler),
        )
        .route(
            "/api/session/{session_id}/revert/commit",
            post(revert_commit_handler),
        )
        .route("/api/event", get(event_feed::event_subscribe_handler))
        .route("/api/location", get(aliases::location_get_handler))
        .route(
            "/api/location/reload",
            post(aliases::location_reload_handler),
        )
        .route("/api/agent", get(aliases::agent_list_handler))
        .route("/api/agent/{agent_id}", get(aliases::agent_get_handler))
        .route("/api/model", get(aliases::model_list_handler))
        .route("/api/model/default", get(aliases::model_default_handler))
        .route(
            "/api/provider/{provider_id}",
            get(aliases::provider_get_handler),
        )
        .route("/api/config", get(aliases::config_get_handler))
        .route("/api/config/shell", get(aliases::config_shells_handler))
        .route(
            "/api/experimental/config",
            axum::routing::patch(aliases::config_update_handler),
        )
        .route("/api/experimental/flag", get(aliases::flag_get_handler))
        .route("/api/command", get(aliases::command_list_handler))
        .route("/api/skill", get(aliases::skill_list_handler))
        .route(
            "/api/experimental/skill/{skill_id}/file/{*file}",
            get(aliases::skill_file_handler),
        )
        .route("/api/info", get(aliases::server_info_handler))
        .route("/api/reference", get(aliases::reference_list_handler))
        .route("/api/project", get(projects::project_list_handler))
        .route(
            "/api/project/{project_id}",
            axum::routing::patch(projects::project_update_handler),
        )
        .route(
            "/api/worktree",
            get(projects::worktree_list_handler)
                .post(projects::worktree_create_handler)
                .delete(projects::worktree_remove_handler),
        )
        .route(
            "/api/worktree/refresh",
            post(projects::worktree_refresh_handler),
        )
        .route("/api/vcs", get(vcs::vcs_info_handler))
        .route("/api/vcs/init", post(vcs::vcs_init_handler))
        .route("/api/vcs/base", get(vcs::vcs_base_handler))
        .route("/api/vcs/status", get(vcs::vcs_status_handler))
        .route("/api/vcs/branch", get(vcs::vcs_branches_handler))
        .route("/api/vcs/diff", get(vcs::vcs_diff_handler))
        .route("/api/fs/read/{*path}", get(fs_routes::fs_read_handler))
        .route("/api/fs/list", get(fs_routes::fs_list_handler))
        .route("/api/fs/find", get(fs_routes::fs_find_handler))
        .route(
            "/api/experimental/fs/write",
            post(fs_routes::fs_write_handler)
                .layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route(
            "/api/experimental/fs/watch",
            post(fs_routes::fs_watch_handler).delete(fs_routes::fs_unwatch_handler),
        )
        .route(
            "/api/debug/heap-dump",
            post(aliases::debug_heap_dump_handler),
        )
        .route(
            "/api/debug/location",
            get(aliases::debug_location_list_handler).delete(aliases::debug_location_evict_handler),
        )
        .route(
            "/api/experimental/migration/v1",
            get(aliases::migration_v1_status_handler),
        )
        .route("/api/pair", post(aliases::server_pair_handler))
        .route("/auth/connect/{code}", get(aliases::server_connect_handler))
        .route("/api/session/{session_id}/diff", get(session_diff_handler))
        .route(
            "/api/session/{session_id}/prompt",
            post(session_prompt::session_prompt_handler),
        )
        .route(
            "/api/session/{session_id}/inbox",
            get(session_prompt::session_inbox_list_handler),
        )
        .route(
            "/api/session/{session_id}/inbox/{inbox_id}",
            axum::routing::delete(session_prompt::session_inbox_cancel_handler)
                .patch(session_prompt::session_inbox_update_handler),
        )
        .route(
            "/api/experimental/session/{session_id}/wait",
            post(session_wait_handler),
        )
        .route(
            "/api/experimental/session/{session_id}/export",
            get(session_export_handler),
        )
        .route(
            "/api/experimental/session/import",
            post(session_import_handler),
        )
        .route(
            "/api/session/{session_id}/interrupt",
            post(session_interrupt_handler),
        )
        .route(
            "/api/session/{session_id}/agent",
            post(session_switch_agent_handler),
        )
        .route(
            "/api/session/{session_id}/model",
            post(session_switch_model_handler),
        )
        .route("/api/session/{session_id}/move", post(session_move_handler))
        .route("/api/session/{session_id}/view", post(session_view_handler))
        .route(
            "/api/session/{session_id}/environment",
            axum::routing::put(session_environment_handler),
        )
        .route("/api/form", get(permissions::form_list_handler))
        .route("/api/plugin", get(permissions::plugin_list_handler))
        .route("/api/plugin/gui", get(permissions::plugin_gui_handler))
        .route("/api/plugin/check", post(permissions::plugin_check_handler))
        .route(
            "/api/plugin/update",
            post(permissions::plugin_update_handler),
        )
        .route(
            "/api/experimental/voice/models",
            get(permissions::voice_models_handler),
        )
        .route(
            "/api/experimental/voice/session",
            post(permissions::voice_session_handler),
        )
        .route(
            "/api/experimental/browser/tunnel",
            get(browser_tunnel_handler),
        )
        .route(
            "/api/permission/request",
            get(permissions::permission_request_list_handler),
        )
        .route(
            "/api/permission/saved",
            get(permissions::permission_saved_list_handler),
        )
        .route(
            "/api/permission/saved/{id}",
            axum::routing::patch(permissions::permission_saved_update_handler)
                .delete(permissions::permission_saved_remove_handler),
        )
        .route(
            "/api/session/{session_id}/permission",
            post(permissions::session_permission_create_handler)
                .get(permissions::session_permission_list_handler),
        )
        .route(
            "/api/session/{session_id}/permission/{request_id}",
            get(permissions::session_permission_get_handler),
        )
        .route(
            "/api/session/{session_id}/permission/{request_id}/reply",
            post(permissions::session_permission_reply_handler),
        )
        .route(
            "/api/session/{session_id}/compact",
            post(session_compact_handler),
        )
        .route(
            "/api/session/{session_id}/command",
            post(session_command_handler),
        )
        .route(
            "/api/experimental/session/{session_id}/skill",
            post(session_skill_handler),
        )
        .route(
            "/api/session/{session_id}/synthetic",
            post(session_synthetic_handler),
        )
        .route(
            "/api/session/{session_id}/shell",
            post(session_shell_handler),
        )
        .route(
            "/api/session/{session_id}/background",
            post(session_background_handler),
        )
        .route(
            "/api/experimental/session/{session_id}/instructions/entries",
            get(session_instruction_entries_handler),
        )
        .route(
            "/api/experimental/session/{session_id}/instructions/entries/{key}",
            axum::routing::put(session_instruction_entry_put_handler)
                .delete(session_instruction_entry_remove_handler),
        )
        .route("/api/rpc/{rpc_id}/{method}", post(rpc_call_handler))
        .route("/api/experimental/space/write", post(space_write_handler))
        .route("/api/experimental/space/sync", post(space_sync_handler))
        .route(
            "/api/experimental/space/subscribe",
            post(space_subscribe_handler),
        )
        .route(
            "/api/experimental/space/unsubscribe",
            post(space_unsubscribe_handler),
        )
        .route("/api/experimental/space/reset", post(space_reset_handler))
        .route(
            "/api/experimental/blob",
            get(blob_list_handler)
                .post(blob_create_handler)
                .layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route(
            "/api/experimental/blob/{blob_id}",
            get(blob_get_handler)
                .patch(blob_update_handler)
                .delete(blob_remove_handler),
        )
        .route(
            "/api/experimental/blob/{blob_id}/content",
            get(blob_content_handler),
        )
        .route("/api/experimental/media/{hash}", get(media_get_handler))
        .route(
            "/api/experimental/session/{session_id}/context/usage",
            get(context_usage_handler),
        )
        .route(
            "/api/experimental/session/{session_id}/context/raw",
            get(context_raw_handler),
        )
        .route("/api/agent-catalog", get(agent_catalog_handler))
        .route("/api/config/agents", get(agents_config_handler))
        .route(
            "/api/config/agents/{key}",
            get(agent_config_handler)
                .put(save_agent_handler)
                .delete(delete_agent_handler),
        )
        .route(
            "/api/config/agents/{key}/preview",
            post(preview_agent_handler),
        )
        .route(
            "/api/config/agents/{key}/duplicate",
            post(duplicate_agent_handler),
        )
        .route(
            "/api/workspaces",
            get(workspaces_handler).post(add_workspace_handler),
        )
        .route(
            "/api/workspaces/{workspace_id}/clone",
            post(clone_workspace_handler),
        )
        .route(
            "/api/workspaces/{workspace_id}",
            get(workspace_handler).delete(remove_workspace_handler),
        )
        .route(
            "/api/workspaces/{workspace_id}/agent-binding",
            get(workspace_agent_binding_handler)
                .put(set_workspace_agent_binding_handler)
                .delete(clear_workspace_agent_binding_handler),
        )
        .route(
            "/api/workspaces/{workspace_id}/files",
            get(workspace_files_handler),
        )
        .route(
            "/api/workspaces/{workspace_id}/file",
            get(workspace_file_handler),
        )
        .route(
            "/api/workspaces/{workspace_id}/chats",
            get(chats_handler).post(create_chat_handler),
        )
        .route(
            "/api/workspaces/{workspace_id}/chats/{chat_id}",
            get(chat_handler).delete(delete_chat_handler),
        )
        .route(
            "/api/workspaces/{workspace_id}/chats/{chat_id}/title",
            put(rename_chat_handler),
        )
        .route(
            "/api/workspaces/{workspace_id}/chats/{chat_id}/messages",
            post(add_message_handler),
        )
        .route(
            "/api/ui/state",
            get(ui_state_handler).put(save_ui_state_handler),
        )
        .route("/api/session/reset", post(session_reset_handler))
        .route("/api/harness", get(harness_handler))
        .route("/api/data/export", get(export_data_handler))
        .route(
            "/api/data/import",
            post(import_data_handler).layer(DefaultBodyLimit::max(512 * 1024 * 1024)),
        )
        .route("/api/migration/status", get(migration_status_handler))
        .route("/api/migration/import", post(migration_import_handler))
        .route(
            "/api/workspaces/{workspace_id}/chats/{chat_id}/subagents",
            get(subagents_handler),
        )
        .route(
            "/api/workspaces/{workspace_id}/subagents/{child_id}",
            get(subagent_handler),
        )
        .route(
            "/api/workspaces/{workspace_id}/chats/{chat_id}/attachments",
            post(upload_attachments_handler).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route(
            "/api/workspaces/{workspace_id}/chats/{chat_id}/attachments/{attachment_id}",
            get(attachment_handler),
        )
        .route(
            "/api/workspaces/{workspace_id}/chats/{chat_id}/attachments/{attachment_id}/preview",
            get(attachment_preview_handler),
        )
        .route(
            "/api/workspaces/{workspace_id}/chats/{chat_id}/rewind",
            post(rewind_chat_handler),
        )
        .route(
            "/api/workspaces/{workspace_id}/chats/{chat_id}/fork",
            post(fork_chat_handler),
        )
        .route("/api/chat/{chat_id}/mode", post(chat_mode_handler))
        .route("/api/chat/{chat_id}/state", get(chat_state_handler))
        .route("/api/steer", post(steer_handler))
        .route("/api/followup", post(follow_up_handler))
        .route("/api/inbox", get(inbox_handler))
        .route("/api/pty", get(pty_list_handler).post(pty_create_handler))
        .route(
            "/api/pty/{id}",
            get(pty_get_handler)
                .put(pty_update_handler)
                .delete(pty_remove_handler),
        )
        .route(
            "/api/pty/{id}/connect-token",
            post(pty_connect_token_handler),
        )
        .route("/api/pty/{id}/connect", get(pty_connect_handler))
        .route("/api/pty/{id}/write", post(pty_write_handler))
        .route("/api/pty/{id}/output", get(pty_output_handler))
        .route(
            "/api/shell",
            get(shell_list_handler).post(shell_create_handler),
        )
        .route(
            "/api/shell/{id}",
            get(shell_get_handler).delete(shell_remove_handler),
        )
        .route("/api/shell/{id}/output", get(shell_output_handler))
        .route("/api/browser/preview", post(browser_preview_handler))
        .route("/api/chats/{chat_id}/inbox", get(chat_inbox_handler))
        .route(
            "/api/chats/{chat_id}/inbox/{item}",
            delete(cancel_inbox_handler),
        )
        .route(
            "/api/chats/{chat_id}/messages/{message_id}",
            get(message_handler),
        )
        .route("/api/chats/{chat_id}/snapshots", get(snapshots_handler))
        .route(
            "/api/chats/{chat_id}/snapshots/{snap_id}/restore",
            post(restore_snapshot_handler),
        )
        .route(
            "/api/chats/{chat_id}/runs/{run_id}/restore",
            post(restore_run_handler),
        )
        .route("/api/runs/{run_id}/undo", post(undo_run_handler))
        .route("/api/pairing", get(pairing_handler))
        .route("/api/pairing/rotate", post(pairing_rotate_handler))
        .route(
            "/api/pairing/devices",
            get(pairing_devices_handler).post(pairing_issue_handler),
        )
        .route(
            "/api/pairing/devices/{device_id}",
            delete(pairing_revoke_handler),
        )
        .route(
            "/api/groups",
            get(groups_handler).post(create_group_handler),
        )
        .route("/api/groups/trash", get(group_trash_handler))
        .route(
            "/api/groups/trash/{folder}/restore",
            post(group_restore_handler),
        )
        .route(
            "/api/groups/trash/{folder}",
            delete(group_permanent_delete_handler),
        )
        .route(
            "/api/groups/{project_id}",
            get(group_handler)
                .patch(group_patch_handler)
                .delete(group_delete_handler),
        )
        .route("/api/groups/{project_id}/start", post(group_start_handler))
        .route("/api/groups/{project_id}/pause", post(group_pause_handler))
        .route("/api/groups/{project_id}/stop", post(group_stop_handler))
        .route("/api/groups/{project_id}/close", post(group_close_handler))
        .route(
            "/api/groups/{project_id}/restart",
            post(group_restart_handler),
        )
        .route("/api/groups/{project_id}/plan", post(group_plan_handler))
        .route(
            "/api/groups/{project_id}/approve-plan",
            post(group_approve_plan_handler),
        )
        .route(
            "/api/groups/{project_id}/messages",
            post(group_message_handler),
        )
        .route("/api/groups/{project_id}/runs", get(group_runs_handler))
        .route("/api/agents", get(agents_handler))
        .route("/api/agents/{agent_id}", get(agent_handler))
        .route("/api/agents/{agent_id}/cancel", post(agent_cancel_handler))
        .route("/api/experimental/job", get(job_list_handler))
        .route(
            "/api/experimental/job/{id}/cancel",
            post(job_cancel_handler),
        )
        .route(
            "/api/experimental/session/{session_id}/terminal/read",
            get(persistent_pty_read_handler),
        )
        .route(
            "/api/experimental/session/{session_id}/terminal",
            get(persistent_pty_list_handler).post(persistent_pty_create_handler),
        )
        .route(
            "/api/experimental/persistent-pty/shutdown",
            post(persistent_pty_shutdown_handler),
        )
        .route(
            "/api/experimental/persistent-pty/handoff",
            post(persistent_pty_handoff_handler),
        )
        .route(
            "/api/experimental/persistent-pty/{pty_id}",
            get(persistent_pty_get_handler)
                .put(persistent_pty_update_handler)
                .delete(persistent_pty_remove_handler),
        )
        .route(
            "/api/experimental/persistent-pty/{pty_id}/snapshot",
            get(persistent_pty_snapshot_handler),
        )
        .route(
            "/api/experimental/persistent-pty/{pty_id}/connect-token",
            post(persistent_pty_connect_token_handler),
        )
        .route(
            "/api/experimental/persistent-pty/{pty_id}/connect",
            get(persistent_pty_connect_handler),
        )
        .route(
            "/api/agents/{agent_id}/message",
            post(agent_message_handler),
        )
        .route("/api/agents/{agent_id}/diff", get(agent_diff_handler))
        .route("/api/agents/{agent_id}/merge", post(agent_merge_handler))
        .route(
            "/api/agents/{agent_id}/discard",
            post(agent_discard_handler),
        )
        .route("/api/mcp/servers", get(mcp_servers_handler))
        .route("/api/mcp/resource", get(mcp_resource_catalog_handler))
        .route(
            "/api/experimental/mcp/{server}/app/resource",
            post(mcp_app_resource_handler),
        )
        .route(
            "/api/experimental/mcp/{server}/app/call",
            post(mcp_app_call_handler),
        )
        .route(
            "/api/experimental/client-mcp/token",
            post(client_mcp::client_mcp_token_handler),
        )
        .route(
            "/api/experimental/client-mcp",
            get(client_mcp::client_mcp_ws_handler),
        )
        .route("/api/integration", get(integration_list_handler))
        .route(
            "/api/integration/{integration_id}",
            get(integration_get_handler),
        )
        .route(
            "/api/integration/{integration_id}/connect/key",
            post(integration_connect_key_handler),
        )
        .route(
            "/api/integration/{integration_id}/connect/external",
            post(integration_connect_external_handler),
        )
        .route(
            "/api/integration/{integration_id}/connect/oauth",
            post(integration_oauth_connect_handler),
        )
        .route(
            "/api/integration/{integration_id}/connect/oauth/{attempt_id}",
            get(integration_oauth_status_handler).delete(integration_oauth_cancel_handler),
        )
        .route(
            "/api/integration/{integration_id}/connect/oauth/{attempt_id}/complete",
            post(integration_oauth_complete_handler),
        )
        .route(
            "/api/integration/{integration_id}/connect/command",
            post(integration_command_connect_handler),
        )
        .route(
            "/api/integration/{integration_id}/connect/command/{attempt_id}",
            get(integration_command_status_handler).delete(integration_command_cancel_handler),
        )
        .route(
            "/api/experimental/integration/wellknown",
            post(integration_wellknown_add_handler),
        )
        .route(
            "/api/credential",
            get(credential_list_handler).post(credential_create_handler),
        )
        .route(
            "/api/credential/{credential_id}",
            axum::routing::patch(credential_update_handler).delete(credential_remove_handler),
        )
        .route(
            "/api/credential/{credential_id}/activate",
            post(credential_activate_handler),
        )
        .route(
            "/api/experimental/secret",
            get(env_secret_list_handler)
                .put(env_secret_set_handler)
                .delete(env_secret_remove_handler),
        )
        .route("/api/experimental/usage/limits", get(usage_limits_handler))
        .route("/api/websearch/provider", get(websearch_providers_handler))
        .route("/api/websearch", post(websearch_query_handler))
        .route(
            "/api/mcp/servers/{server_name}",
            post(mcp_upsert_handler).delete(mcp_delete_handler),
        )
        .route(
            "/api/mcp/servers/{server_name}/restart",
            post(mcp_restart_handler),
        )
        .route(
            "/api/mcp/servers/{server_name}/connect",
            post(mcp_connect_handler),
        )
        .route(
            "/api/mcp/servers/{server_name}/disconnect",
            post(mcp_disconnect_handler),
        )
        .route(
            "/api/groups/{project_id}/update",
            post(group_update_handler),
        )
        .route(
            "/api/groups/{project_id}/items/{item_id}/approval",
            post(group_approval_handler),
        )
        .route(
            "/api/schedules",
            get(schedules_handler).post(create_schedule_handler),
        )
        .route(
            "/api/experimental/automation",
            get(automation_list_handler).post(automation_create_handler),
        )
        .route(
            "/api/experimental/automation/{automation_id}",
            get(automation_get_handler)
                .patch(automation_update_handler)
                .delete(automation_delete_handler),
        )
        .route(
            "/api/experimental/automation/{automation_id}/pause",
            post(automation_pause_handler),
        )
        .route(
            "/api/experimental/automation/{automation_id}/resume",
            post(automation_resume_handler),
        )
        .route(
            "/api/experimental/automation/{automation_id}/run",
            post(automation_run_handler),
        )
        .route(
            "/api/experimental/artifacts/providers",
            get(artifact_providers_handler),
        )
        .route(
            "/api/experimental/artifacts",
            get(artifact_list_route).post(artifact_create_route),
        )
        .route(
            "/api/experimental/artifacts/{artifact_id}",
            get(artifact_get_route)
                .patch(artifact_update_route)
                .delete(artifact_delete_route),
        )
        .route(
            "/api/experimental/artifacts/{artifact_id}/view",
            get(artifact_view_route),
        )
        .route(
            "/api/experimental/artifacts/{artifact_id}/view/{*path}",
            get(artifact_view_wildcard_route),
        )
        .route("/api/experimental/push", get(push_get_handler))
        .route(
            "/api/experimental/push/device/{device_id}",
            axum::routing::put(push_device_register_handler)
                .patch(push_device_update_handler)
                .delete(push_device_remove_handler),
        )
        .route(
            "/api/experimental/push/device/{device_id}/session/{session_id}",
            axum::routing::put(push_device_session_set_handler)
                .delete(push_device_session_remove_handler),
        )
        .route(
            "/api/experimental/push/session/{session_id}",
            axum::routing::put(push_session_set_handler).delete(push_session_remove_handler),
        )
        .route(
            "/api/experimental/push/settings",
            axum::routing::put(push_settings_handler),
        )
        .route(
            "/api/experimental/generate/text",
            post(generate_text_handler),
        )
        .route("/api/experimental/generate", post(generate_text_handler))
        .route(
            "/api/experimental/generate/image",
            post(generate_image_handler),
        )
        .route(
            "/api/experimental/generate/transcription",
            post(generate_transcription_handler),
        )
        .route(
            "/api/experimental/generate/video",
            post(generate_video_handler),
        )
        .route(
            "/api/experimental/generate/video/{video_id}",
            get(generate_video_get_handler),
        )
        .route(
            "/api/experimental/generate/decisions",
            post(generate_decisions_handler),
        )
        .route(
            "/api/schedules/{schedule_id}",
            delete(delete_schedule_handler),
        )
        .route("/api/turn_detection", get(voice::turn_detection_handler))
        .route(
            "/api/vision/frame",
            post(screen_routes::vision_frame_handler)
                .layer(DefaultBodyLimit::max(16 * 1024 * 1024)),
        )
        .route("/api/voice/ws", get(screen_routes::voice_ws_handler))
        .route("/api/tts", post(voice::tts_handler))
        .route("/api/tts/stream", post(voice::tts_stream_handler))
        .route("/api/tts/cancel", post(voice::tts_cancel_handler))
        .route("/api/voice/status", get(voice::voice_status_handler))
        .route("/api/voice/interrupt", post(voice::voice_interrupt_handler))
        .route("/api/voice/warm_tts", post(voice::tts_warm_handler))
        .route("/api/voice/release_tts", post(voice::tts_release_handler))
        .route("/api/voice/release_asr", post(voice::release_asr_handler))
        .route("/api/voice/warm_stt", post(voice::stt_warm_handler))
        .route("/api/voice/tts_status", get(voice::tts_status_handler))
        .route(
            "/api/transcribe",
            post(voice::transcribe_handler).layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route("/api/canvas/{chat_id}/status", get(canvas_status_handler))
        .route(
            "/api/notes/{scope_type}/{scope_id}",
            get(list_notes_handler),
        )
        .route("/api/notes", post(create_note_handler))
        .route(
            "/api/notes/{note_id}",
            patch(update_note_handler).delete(delete_note_handler),
        )
        .route("/api/cloud/status", get(cloud_status_handler))
        .route(
            "/api/cloud/config",
            get(cloud_config_handler).post(cloud_config_save_handler),
        )
        .route("/api/cloud/test", post(cloud_test_handler))
        .route("/api/cloud/connect", get(cloud_connect_handler))
        .route("/api/cloud/handoffs", get(cloud_handoffs_handler))
        .route(
            "/api/cloud/handoffs/{handoff_id}",
            get(cloud_handoff_handler),
        )
        .route(
            "/api/cloud/handoffs/{handoff_id}/retry",
            post(cloud_retry_handler),
        )
        .route(
            "/api/cloud/handoffs/{handoff_id}/stop",
            post(cloud_stop_handler),
        )
        .route(
            "/api/cloud/handoffs/{handoff_id}/export",
            get(cloud_export_handler),
        )
        .route(
            "/api/cloud/handoffs/{handoff_id}/pull",
            post(cloud_pull_handler),
        )
        .route(
            "/api/cloud/handoffs/{handoff_id}/apply",
            post(cloud_apply_handler),
        )
        .route("/api/cloud/send", post(cloud_send_handler))
        .route(
            "/api/cloud/receive",
            post(cloud_receive_handler).layer(DefaultBodyLimit::max(512 * 1024 * 1024)),
        )
        .merge(if stark_config::flags::enabled("machines") {
            machines::machine_router()
        } else {
            Router::new()
        })
        // `origin_guard` is added last so it runs before auth/CORS. The CORS
        // layer stays permissive for the allowed origins; disallowed browser
        // origins never reach it.
        .layer(CorsLayer::permissive())
        .layer(TraceLayer::new_for_http())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .layer(middleware::from_fn(origin_guard));

    // The PWA is optional: a server built for the desktop does not ship a
    // web directory. When one is present, serve it same-origin so `api_url`,
    // WebSocket URL derivation, service workers and getUserMedia all agree.
    // Static files are added after the API layers and are intentionally
    // public; the API keeps its pairing gate.
    let app = if let Some(web) = static_web_dir() {
        tracing::info!("serving web shell from {}", web.display());
        let index = web.join("index.html");
        app.fallback_service(ServeDir::new(&web).not_found_service(ServeFile::new(index)))
    } else {
        app
    };

    let app = app.with_state(state.clone());

    // Code Mode `opencode://` fetch reaches this process's API in-process,
    // already signed in (upstream `CodeModeApi`): a loopback ConnectInfo
    // keeps the pairing middleware's local exemption, exactly like a call
    // from this machine. The permission gate runs host-side before this.
    {
        let api_app = app.clone();
        stark_tools::install_api_fetch_hook(std::sync::Arc::new(move |request| {
            let api_app = api_app.clone();
            Box::pin(async move {
                use tower::ServiceExt;
                let method = request
                    .method
                    .parse::<axum::http::Method>()
                    .map_err(|error| error.to_string())?;
                let mut builder = axum::http::Request::builder()
                    .method(method)
                    .uri(request.path.as_str());
                for (name, value) in &request.headers {
                    builder = builder.header(name.as_str(), value.as_str());
                }
                let mut http_request = builder
                    .body(axum::body::Body::from(request.body))
                    .map_err(|error| error.to_string())?;
                http_request
                    .extensions_mut()
                    .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                        [127, 0, 0, 1],
                        0,
                    ))));
                let response = api_app
                    .oneshot(http_request)
                    .await
                    .map_err(|error| error.to_string())?;
                let status = response.status().as_u16();
                let headers: Vec<(String, String)> = response
                    .headers()
                    .iter()
                    .filter_map(|(name, value)| {
                        value
                            .to_str()
                            .ok()
                            .map(|text| (name.as_str().to_string(), text.to_string()))
                    })
                    .collect();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(stark_tools::ApiFetchResponse {
                    status,
                    headers,
                    body: body.to_vec(),
                })
            })
        }));
    }

    let host = std::env::var("STARK_HOST")
        .or_else(|_| std::env::var("STARK_BIND"))
        .unwrap_or_else(|_| "127.0.0.1".to_string());
    let port = std::env::var("STARK_PORT").unwrap_or_else(|_| "8124".to_string());
    let address = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&address).await?;
    background.push(tokio::spawn(schedule_loop(
        scheduler_state,
        shutdown.clone(),
    )));
    fs_routes::init_file_watch(state.event_feed.clone());
    // MCP bus publishing: lifecycle + experimental event hooks in
    // stark-tools republish onto the global event feed.
    {
        let feed = state.event_feed.clone();
        stark_tools::set_mcp_bus_hook(Arc::new(move |event_type, data| {
            feed.publish(&ServerEvent::new(&event_type, data));
        }));
    }
    // Global event feed relay: RunManager tap -> EventFeed publish.
    {
        let feed = state.event_feed.clone();
        let mut global_rx = state.runs.subscribe_global();
        background.push(tokio::spawn(async move {
            loop {
                match global_rx.recv().await {
                    Ok(event) => feed.publish(&event),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                        tracing::warn!(missed, "global event tap lagged; events dropped");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }));
    }
    // Config watcher (upstream fs watcher + debounced reload):
    // publish `config.updated` when the config signature changes.
    background.push(spawn_config_watcher(
        state.config.clone(),
        state.event_feed.clone(),
        shutdown.clone(),
    ));
    // Permission/form service events relay onto session streams + feed.
    background.push(spawn_session_relay(
        state.clone(),
        permission_rx,
        "permission",
    ));
    background.push(spawn_session_relay(state.clone(), forms_rx, "form"));
    background.push(tokio::spawn(push_watcher::push_watcher_loop(
        state.clone(),
        shutdown.clone(),
    )));
    if stark_config::flags::enabled("home_memory") {
        let hm_state = state.clone();
        let hm_shutdown = shutdown.clone();
        background.push(tokio::spawn(async move {
            loop {
                match stark_core::plugins::run_home_memory_maintenance(
                    &hm_state.store,
                    &hm_state.harness_root,
                )
                .await
                {
                    Ok(true) => tracing::info!("home-memory maintenance prompted"),
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!("home-memory maintenance failed: {error}")
                    }
                }
                if !sleep_or_shutdown(std::time::Duration::from_secs(3600), &hm_shutdown).await {
                    break;
                }
            }
        }));
    }
    // Code Mode snapshot sweep (upstream snapshot-sweep.ts: boot sweep,
    // then hourly; only with full Code Mode on). Kept = running
    // codemode job ids.
    {
        let sweep_root = state.harness_root.clone();
        let sweep_shutdown = shutdown.clone();
        background.push(tokio::spawn(async move {
            loop {
                if stark_config::flags::enabled("full_codemode") {
                    let registry =
                        stark_tools::job_registry::JobRegistry::for_root(sweep_root.clone());
                    let keep: std::collections::HashSet<String> = registry
                        .list(
                            &stark_tools::job_registry::JobFilter {
                                kind: Some(stark_tools::job_registry::JobKind::Codemode),
                                status: Some(stark_tools::job_registry::JobStatus::Running),
                                ..Default::default()
                            },
                            &|_| None,
                        )
                        .into_iter()
                        .map(|info| info.id)
                        .collect();
                    stark_tools::sweep_code_mode_snapshots(&sweep_root, &keep);
                }
                if !sleep_or_shutdown(std::time::Duration::from_secs(3600), &sweep_shutdown).await {
                    break;
                }
            }
        }));
    }
    // Console remote-config poll (upstream OpencodePlugin polling:
    // 5min + jitter 0-60s, only while connected). Applies the
    // sanitized integration document into the layered config.
    {
        let console_state = state.clone();
        let console_shutdown = shutdown.clone();
        background.push(tokio::spawn(async move {
            let cache: Arc<
                std::sync::Mutex<Option<(String, stark_core::console::ConsoleSnapshot)>>,
            > = Arc::new(std::sync::Mutex::new(None));
            loop {
                match stark_core::console::console_snapshot(&console_state.store, &cache, false)
                    .await
                {
                    Ok((Some(snapshot), Some(_key))) => {
                        // Console skills materialize to disk so the
                        // ordinary catalog discovers them.
                        stark_core::console::materialize_console_skills(
                            &console_state.harness_root,
                            &snapshot.skills,
                        );
                        stark_core::console::set_current_instructions(
                            snapshot
                                .instructions
                                .iter()
                                .filter_map(|item| {
                                    Some((
                                        item.get("id")?.as_str()?.to_string(),
                                        item.get("content")?.as_str()?.to_string(),
                                    ))
                                })
                                .collect(),
                        );
                        if snapshot.document.is_some()
                            || snapshot.watches
                            || snapshot.lists
                            || snapshot.artifacts
                        {
                            let mut entries = stark_config::document::load_documents(
                                &console_state.harness_root,
                                None,
                            );
                            stark_core::console::publish_console_snapshot(&mut entries, &snapshot);
                            stark_core::console::set_console_entries(
                                &console_state.harness_root,
                                entries,
                            );
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!("failed to load OpenCode provider config: {error}");
                    }
                }
                let jitter = (console_state.harness_root.as_os_str().len() % 61) as u64;
                if !sleep_or_shutdown(
                    std::time::Duration::from_secs(300 + jitter),
                    &console_shutdown,
                )
                .await
                {
                    break;
                }
            }
        }));
    }
    // Console event watches connection (upstream hub `run`):
    // WebSocket first, long-poll fallback, only while the
    // console_watches flag is on and a credential is active.
    {
        let watch_state = state.clone();
        let watch_shutdown = shutdown.clone();
        background.push(tokio::spawn(async move {
            if stark_config::flags::enabled("console_watches") {
                watches::watches_loop(watch_state, watch_shutdown).await;
            }
        }));
    }
    background.push(tokio::spawn(group_loop(
        group_runner_state,
        shutdown.clone(),
    )));
    background.push(tokio::spawn(canvas_loop(canvas_state, shutdown.clone())));
    background.push(tokio::spawn(agent_loop(agent_state, shutdown.clone())));
    background.push(tokio::spawn(inbox_loop(inbox_state, shutdown.clone())));
    tracing::info!("stark-server listening on http://{address}");

    let signal_state = state.clone();
    let signal_shutdown = shutdown.clone();
    let signal_task = tokio::spawn(async move {
        shutdown_signal().await;
        tracing::info!("shutdown signal received");
        // Handoff first: suspend live full-mode Code Mode jobs so the next
        // server resumes them from their snapshots (upstream suspendAll).
        let suspended = stark_tools::suspend_code_mode_jobs(&signal_state.harness_root).await;
        if suspended > 0 {
            tracing::info!("shutdown: suspended {suspended} Code Mode run(s) for resume");
        }
        signal_state.permissions.close().await;
        signal_state.forms.close().await;
        signal_shutdown.cancel();
        let runs = signal_state.runs.cancel_all();
        let children = stark_core::cancel_all_child_runs();
        let agents = stark_core::cancel_all_agent_runs();
        signal_state.ptys.kill_all();
        tracing::info!(
            "shutdown: cancelled {runs} run(s), {children} child run(s), {agents} agent run(s)"
        );
    });

    let server_shutdown = shutdown.clone();
    let server = async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move { server_shutdown.cancelled().await })
        .await
    };
    tokio::pin!(server);
    let grace = shutdown.clone();
    let deadline = async move {
        grace.cancelled().await;
        tokio::time::sleep(std::time::Duration::from_secs(15)).await;
    };
    let server_error = tokio::select! {
        result = &mut server => result.err(),
        _ = deadline => {
            tracing::warn!("graceful shutdown exceeded 15s; closing remaining connections");
            None
        }
    };

    // Stop loops and runs even when the server ended on its own (for example a
    // listener error) instead of a signal. Give loops a short cooperative
    // window first: aborting one halfway through `spawn_agent_run` can strand
    // a claimed run that no task will finish. Anything still running after the
    // window is aborted, then the admission gate and cancellation sweep run.
    shutdown.cancel();
    signal_task.abort();
    let _ = signal_task.await;
    let drain_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while tokio::time::Instant::now() < drain_deadline
        && background.iter().any(|handle| !handle.is_finished())
    {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    for handle in &background {
        if !handle.is_finished() {
            handle.abort();
        }
    }
    let runs = state.runs.cancel_all();
    let children = stark_core::cancel_all_child_runs();
    let agents = stark_core::cancel_all_agent_runs();
    state.ptys.kill_all();
    if runs + children + agents > 0 {
        tracing::info!(
            "shutdown: cancelled {runs} run(s), {children} child run(s), {agents} agent run(s)"
        );
    }
    wait_for_runs(&state, std::time::Duration::from_secs(10)).await;
    for handle in background {
        let _ = handle.await;
    }
    if tokio::time::timeout(std::time::Duration::from_secs(5), state.store.close())
        .await
        .is_err()
    {
        tracing::warn!("store close timed out; process exit will release SQLite handles");
    }
    if let Some(error) = server_error {
        return Err(error.into());
    }
    tracing::info!("stark-server stopped");
    Ok(())
}

/// Resolves on Ctrl-C, or on SIGTERM on Unix. Windows process termination that
/// does not go through the console handler still relies on OS-level cleanup;
/// this covers the normal desktop close and developer Ctrl-C paths.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(windows)]
    {
        // A desktop app or test harness may use Ctrl-Break rather than
        // Ctrl-C. Both take the same graceful path.
        let mut ctrl_break = match tokio::signal::windows::ctrl_break() {
            Ok(signal) => signal,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = ctrl_break.recv() => {}
        }
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Sleeps for `duration` unless shutdown starts first. Returns false when the
/// loop should stop.
async fn sleep_or_shutdown(duration: std::time::Duration, shutdown: &CancellationToken) -> bool {
    tokio::select! {
        _ = shutdown.cancelled() => false,
        _ = tokio::time::sleep(duration) => true,
    }
}

/// Waits for top-level and child runs to release their rollout writers. The
/// timeout is a bound, not a guarantee: a provider request that ignores
/// cancellation cannot hold process exit forever.
async fn wait_for_runs(state: &ServerState, timeout: std::time::Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        // A delayed follow-up retry or an already-spawned group task can reach
        // the claim gate just after the first sweep. Re-signal on every tick;
        // admissions are closed, so this drains instead of racing.
        state.runs.cancel_all();
        stark_core::cancel_all_child_runs();
        stark_core::cancel_all_agent_runs();
        let active = state.runs.running_count();
        let children = stark_core::child_run_count();
        if active == 0 && children == 0 {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            tracing::warn!(
                "shutdown: {active} run(s) and {children} child run(s) still active after grace period"
            );
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

async fn canvas_loop(state: ServerState, shutdown: CancellationToken) {
    let store = match CanvasStore::open(&state.harness_root).await {
        Ok(store) => store,
        Err(error) => {
            tracing::warn!("canvas mode disabled: {error}");
            return;
        }
    };
    if let Ok(count) = store.recover_dispatching().await
        && count > 0
    {
        tracing::info!("recovered {count} interrupted canvas wake(s)");
    }
    loop {
        if !sleep_or_shutdown(std::time::Duration::from_secs(1), &shutdown).await {
            break;
        }
        let due = match store.due_wakes(20).await {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!("canvas wake query failed: {error}");
                continue;
            }
        };
        for wake in due {
            let Some(id) = wake["id"].as_str() else {
                continue;
            };
            let Some(chat_id) = wake["chatId"].as_str() else {
                continue;
            };
            let text = wake["text"].as_str().unwrap_or("").to_string();
            if let Err(error) = store.mark_wake(id, "dispatching").await {
                tracing::warn!("canvas wake {id} mark failed: {error}");
                continue;
            }
            let chat = match state.store.get_chat(chat_id).await {
                Ok(Some(chat)) => chat,
                _ => {
                    let _ = store.mark_wake(id, "failed").await;
                    continue;
                }
            };
            let target = match canvas_target(&state, &chat) {
                Ok(target) => target,
                Err(error) => {
                    tracing::warn!("canvas wake {id} target invalid: {error}");
                    let _ = store.mark_wake(id, "failed").await;
                    continue;
                }
            };
            // The wake is a notice in the durable inbox. A live run takes it
            // as a queued follow-up; otherwise the inbox loop starts a run.
            let input = RunInput {
                id: format!("wake-{id}"),
                text,
                images: Vec::new(),
            };
            let outcome = enqueue_follow_up(
                &state,
                &target,
                input,
                "notice",
                Delivery::Queue,
                json!({"wake_id": id}),
            )
            .await;
            let accepted = matches!(
                outcome,
                FollowUpOutcome::Admitted | FollowUpOutcome::Attached | FollowUpOutcome::Queued
            );
            let _ = store
                .mark_wake(id, if accepted { "done" } else { "failed" })
                .await;
        }
    }
}

fn canvas_target(state: &ServerState, chat: &Value) -> Result<RunTarget, String> {
    let workspace_path = chat["workspacePath"].as_str().unwrap_or("");
    let workspace = if workspace_path.trim().is_empty() {
        state.harness_root.clone()
    } else {
        PathBuf::from(workspace_path)
    };
    let workspace_id = {
        let raw = chat["workspaceId"].as_str().unwrap_or("");
        if raw.trim().is_empty() {
            stark_store::HARNESS_WORKSPACE_ID.to_string()
        } else {
            stark_store::canonical_workspace_id(raw)
        }
    };
    let parent = chat["parentChatId"].as_str().unwrap_or("");
    let registry = agent_registry(state);
    let persisted = chat
        .get("agentKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty());
    let agent = if let Some(key) = persisted {
        registry
            .get(key)
            .cloned()
            .ok_or_else(|| format!("agent '{key}' no longer exists; choose another agent"))?
    } else {
        let bound = state
            .registry
            .find_by_path(workspace.to_string_lossy().as_ref())
            .and_then(|record| record.agent_key);
        if let Some(key) = bound.as_deref()
            && let Some(agent) = registry.get(key).cloned()
        {
            agent
        } else if !parent.trim().is_empty() && bound.is_none() {
            // Spawned child with no persisted agent: project children are
            // Developer work; harness children stay with the General agent.
            let scope = if workspace != state.harness_root {
                "developer"
            } else {
                "general"
            };
            match registry.get(scope).cloned() {
                Some(agent) => agent,
                None => {
                    let mut warning = None;
                    route_agent(
                        &registry,
                        &workspace,
                        &state.harness_root,
                        bound.as_deref(),
                        &mut warning,
                    )
                }
            }
        } else {
            let mut warning = None;
            route_agent(
                &registry,
                &workspace,
                &state.harness_root,
                bound.as_deref(),
                &mut warning,
            )
        }
    };
    let agent = prefer_orchestrator_for_main(
        &registry,
        &workspace_id,
        false,
        parent.trim().is_empty(),
        agent,
    );
    let mut effective = agent.clone();
    let model = chat["model"]
        .as_str()
        .filter(|model| !model.trim().is_empty())
        .and_then(|requested| {
            state
                .config
                .resolve_model(&effective.provider, requested)
                .ok()
                .map(|(_, model)| model)
        })
        .unwrap_or_else(|| effective.model.clone());
    effective.model = model.clone();
    let effective = Arc::new(effective);
    Ok(RunTarget {
        chat_id: chat["id"].as_str().unwrap_or("").to_string(),
        workspace_id: workspace_id.to_string(),
        workspace,
        scope: agent.key.to_string(),
        role: Some(agent.display.to_string()),
        model,
        temperature: 0.2,
        depth: 0,
        agent_id: None,
        effective,
    })
}

/// the same key can detect a changed payload.
///
/// Uses FNV-1a over length-prefixed fields instead of `DefaultHasher`: the
/// ledger survives restarts and upgrades, so the fingerprint must not depend on
/// the process or the Rust version.
fn command_fingerprint(request: &RunCommand) -> u64 {
    fn push(bytes: &mut Vec<u8>, value: &[u8]) {
        bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
        bytes.extend_from_slice(value);
    }

    let mut bytes = Vec::new();
    push(&mut bytes, request.prompt.as_bytes());
    push(&mut bytes, request.model.as_bytes());
    bytes.extend_from_slice(&request.temperature.to_bits().to_le_bytes());
    push(&mut bytes, request.workspace_path.as_bytes());
    push(&mut bytes, request.workspace_id.as_bytes());
    push(&mut bytes, request.chat_id.as_bytes());
    push(&mut bytes, request.agent.as_bytes());
    // `id` is identity, not payload: a retry may reuse the same command key
    // with the same prompt id. `delivery` changes behaviour, so it counts.
    if let Some(delivery) = request.delivery {
        push(&mut bytes, delivery.as_str().as_bytes());
    }
    for attachment in &request.attachments {
        push(&mut bytes, attachment.to_string().as_bytes());
    }

    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

enum StartRunError {
    Http(StatusCode, Value),
    AlreadyRunning {
        chat_id: String,
        run_id: Option<String>,
        current_seq: u64,
    },
}

impl StartRunError {
    fn into_http(self) -> (StatusCode, Json<Value>) {
        match self {
            Self::Http(status, body) => (status, Json(body)),
            Self::AlreadyRunning {
                chat_id,
                run_id,
                current_seq,
            } => (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "This chat already has a running agent.",
                    "code": "already_running",
                    "chat_id": chat_id,
                    "run_id": run_id,
                    "current_seq": current_seq,
                })),
            ),
        }
    }
}

fn latest_seq(harness_root: &std::path::Path, chat_id: &str) -> u64 {
    stark_store::rollout::find_rollout(harness_root, chat_id)
        .and_then(|path| stark_store::rollout::latest_ordinal(&path))
        .unwrap_or(0)
}

/// A prompt/message id when the client did not choose one. OpenCode's inbox
/// uses the message id as the inbox key; the same split keeps delivery and
/// receipt checks tied to one identity.
fn next_input_id() -> String {
    format!("msg-{}", &Uuid::new_v4().simple().to_string()[..12])
}

/// Shared admission + launch path for `POST /api/chats/{chat_id}/run`.
async fn start_run(
    state: &ServerState,
    request: RunCommand,
) -> Result<AdmissionReceipt, StartRunError> {
    let mut prompt = request.prompt.trim().to_string();
    if !request.attachments.is_empty() {
        let note = attachment_note(&state.harness_root, &request.attachments);
        if prompt.is_empty() {
            prompt = "Review the attached files.".to_string();
        }
        if !note.is_empty() {
            prompt.push_str(
                "

Attached files:
",
            );
            prompt.push_str(&note);
        }
    }
    if prompt.is_empty() {
        return Err(StartRunError::Http(
            StatusCode::BAD_REQUEST,
            json!({"error": "prompt is required"}),
        ));
    }
    // Drain gate: deploys write this marker, wait for active runs to settle,
    // swap the binary, then remove it. New runs are refused meanwhile so a
    // restart can never kill a delegation mid-flight.
    if state.harness_root.join(".drain").exists() {
        return Err(StartRunError::Http(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({
                "error": "Stark is deploying a new version. Your message was not started — retry in a moment.",
                "draining": true,
            }),
        ));
    }
    // Concurrency cap: bounds parallel runs so a burst degrades into a clear
    // 429 instead of an OOM kill. Raise STARK_MAX_CONCURRENT_RUNS per host.
    let cap = state.runs.limit();
    let running = state.runs.running_count();
    if cap > 0 && running >= cap {
        return Err(StartRunError::Http(
            StatusCode::TOO_MANY_REQUESTS,
            json!({
                "error": format!(
                    "Stark is already running {running} session(s) (limit {cap}). Wait for one to finish or raise STARK_MAX_CONCURRENT_RUNS."
                ),
                "busy": true,
                "running": running,
                "limit": cap,
            }),
        ));
    }

    let chat_id = if request.chat_id.trim().is_empty() {
        Uuid::new_v4().to_string()
    } else {
        request.chat_id.trim().to_string()
    };
    // A retried command returns before routing, audit, model resolution or
    // attachment work. The claim below repeats this check under the admission
    // lock to close the concurrent-first-send race.
    let command_id = request
        .command_id
        .as_ref()
        .map(|id| id.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    if let Some(command_id) = command_id.as_deref() {
        match state
            .runs
            .replay_command(&chat_id, command_id, command_fingerprint(&request))
        {
            Some(Ok(started)) => return Ok(started),
            Some(Err(ClaimError::CommandMismatch)) => {
                return Err(StartRunError::Http(
                    StatusCode::CONFLICT,
                    json!({
                        "error": "This command_id was already used with a different payload.",
                        "code": "command_conflict",
                    }),
                ));
            }
            Some(Err(ClaimError::CommandAbandoned(_))) => {
                return Err(StartRunError::Http(
                    StatusCode::CONFLICT,
                    json!({
                        "error": "This command was accepted but its run never started. Send the message again with a new command_id.",
                        "code": "command_abandoned",
                        "retryable": true,
                    }),
                ));
            }
            Some(Err(_)) => {}
            None => {}
        }
    }
    let workspace = if !request.workspace_path.trim().is_empty() {
        PathBuf::from(request.workspace_path.trim())
    } else if let Ok(Some(path)) = state.store.chat_workspace_path(&chat_id).await
        && !path.trim().is_empty()
    {
        PathBuf::from(path)
    } else {
        state.harness_root.clone()
    };
    let registry = agent_registry(state);
    let prior_chat = state.store.get_chat(&chat_id).await.ok().flatten();
    let workspace_id = if !request.workspace_id.trim().is_empty() {
        stark_store::canonical_workspace_id(&request.workspace_id)
    } else if let Ok(Some(existing)) = state.store.chat_workspace_id(&chat_id).await {
        existing
    } else if request.workspace_path.trim().is_empty() {
        stark_store::HARNESS_WORKSPACE_ID.to_string()
    } else {
        state
            .store
            .workspace_id_for_path(workspace.to_string_lossy().as_ref())
    };
    let mut route_warning = None;
    let requested_agent = request.agent.trim();
    let agent = if !requested_agent.is_empty() {
        registry.get(requested_agent).cloned().ok_or_else(|| {
            StartRunError::Http(
                StatusCode::BAD_REQUEST,
                json!({"error": format!("unknown agent '{requested_agent}'")}),
            )
        })?
    } else {
        // Persisted chat agent wins over workspace routing, so a custom agent
        // keeps its identity on every follow-up turn.
        let persisted = prior_chat
            .as_ref()
            .and_then(|chat| chat.get("agentKey"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|key| !key.trim().is_empty());
        match persisted {
            Some(key) => registry.get(&key).cloned().ok_or_else(|| {
                StartRunError::Http(
                    StatusCode::BAD_REQUEST,
                    json!({
                        "error": format!(
                            "agent '{key}' no longer exists; choose another agent"
                        )
                    }),
                )
            })?,
            None => {
                let binding_key = workspace_binding_key(&workspace);
                let bound = state
                    .store
                    .workspace_agent_binding(&binding_key)
                    .await
                    .ok()
                    .flatten();
                let bound_agent = bound
                    .as_deref()
                    .and_then(|key| registry.get(key).map(|agent| agent.key.clone()));
                if bound_agent.is_none()
                    && let Some(key) = bound.as_deref()
                {
                    let warning = format!(
                        "workspace is pinned to agent '{key}', which no longer exists; using routing"
                    );
                    tracing::warn!(
                        workspace = %workspace.display(),
                        "agent binding is stale: {warning}"
                    );
                    route_warning = Some(warning);
                }
                // Fall back to the project record's bound agent (e.g. DFD).
                let record_bound = if bound_agent.is_none() {
                    state
                        .registry
                        .find_by_path(workspace.to_string_lossy().as_ref())
                        .and_then(|record| record.agent_key)
                } else {
                    None
                };
                route_agent(
                    &registry,
                    &workspace,
                    &state.harness_root,
                    bound_agent.as_deref().or(record_bound.as_deref()),
                    &mut route_warning,
                )
            }
        }
    };
    // Main is the Orchestrator room. A stale built-in `general` key (from an
    // older client) is repaired without overriding
    // an explicit pick, a custom agent, or a spawned child session.
    let is_root = prior_chat
        .as_ref()
        .and_then(|chat| chat.get("parentChatId"))
        .and_then(Value::as_str)
        .is_none_or(|parent| parent.trim().is_empty());
    let agent = prefer_orchestrator_for_main(
        &registry,
        &workspace_id,
        !requested_agent.is_empty(),
        is_root,
        agent,
    );
    let _ = state
        .store
        .record_audit(
            Some(&chat_id),
            None,
            "route_decision",
            Some(&agent.key),
            Some(&workspace.to_string_lossy()),
            &json!({
                "workspace_id": &workspace_id,
                "explicit": !requested_agent.is_empty(),
                "builtin": agent.builtin,
                "route_warning": route_warning,
            }),
        )
        .await;
    let previous_key = prior_chat
        .as_ref()
        .and_then(|chat| chat.get("agentKey"))
        .and_then(Value::as_str);
    let previous_hash = prior_chat
        .as_ref()
        .and_then(|chat| chat.get("agentHash"))
        .and_then(Value::as_str)
        .filter(|hash| !hash.is_empty());
    let agent_changed = previous_key.is_some_and(|key| key.eq_ignore_ascii_case(&agent.key))
        && previous_hash.is_some_and(|hash| hash != agent.definition_hash);
    let mut effective = agent.clone();
    let model = if request.model.trim().is_empty() {
        effective.model.clone()
    } else {
        match state
            .config
            .resolve_model(&effective.provider, request.model.trim())
        {
            Ok((_, model)) => model,
            Err(error) => {
                return Err(StartRunError::Http(
                    StatusCode::BAD_REQUEST,
                    json!({"error": error.to_string()}),
                ));
            }
        }
    };
    // The model picker is a per-run override; keep the provider client in sync
    // with it (the agent config remains the default for the next run).
    effective.model = model.clone();
    let effective = Arc::new(effective);
    let provider = state.provider_for(&effective);

    let (tx, _) = broadcast::channel(RUN_EVENT_CAPACITY);
    let cancel = CancellationToken::new();
    let steering = Arc::new(Mutex::new(VecDeque::new()));
    let follow_up = Arc::new(Mutex::new(VecDeque::new()));
    let run_id = Checkpoint::next_run_id();
    let latest = Arc::new(Mutex::new(None));
    // Read the watermark before admission so a duplicate command can return
    // the exact floor it originally advertised. Replaying a few extra frames
    // is harmless; a floor that is too high would be lossy.
    let after_seq = latest_seq(&state.harness_root, &chat_id);
    let started = AdmissionReceipt {
        chat_id: chat_id.clone(),
        run_id: run_id.clone(),
        after_seq,
        route_warning: route_warning.clone(),
        agent_hash: agent.definition_hash.clone(),
        agent_changed,
    };
    let command = command_id.clone().map(|id| CommandClaim {
        id,
        fingerprint: command_fingerprint(&request),
        receipt: started.clone(),
    });
    match state.runs.claim(
        &chat_id,
        RunClaim {
            run_id: run_id.clone(),
            latest: latest.clone(),
            cancel: cancel.clone(),
            tx: tx.clone(),
            steering: steering.clone(),
            follow_up: follow_up.clone(),
            workspace_path: workspace.to_string_lossy().to_string(),
            command,
        },
    ) {
        Ok(()) => {}
        // Idempotent retry: the original admission is still the answer. No
        // second run is spawned and no second user message is written.
        Err(ClaimError::Replay(started)) => return Ok(*started),
        Err(ClaimError::AlreadyRunning) => {
            // OpenCode's session inbox: a prompt sent while busy is admitted
            // to the inbox instead of refused, and the live run takes it as a
            // steer or a queued follow-up. Old clients omit `delivery` and
            // keep the `409 already_running` behaviour.
            if let Some(delivery) = request.delivery {
                let input_id = request
                    .id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(next_input_id);
                let metadata = json!({
                    "workspace_id": &workspace_id,
                    "workspace_path": workspace.to_string_lossy(),
                    "agent": &agent.key,
                    "model": &model,
                    "temperature": request.temperature,
                    "attachments": &request.attachments,
                });
                let inserted = state
                    .store
                    .admit_input(
                        &chat_id,
                        &input_id,
                        "prompt",
                        delivery.as_str(),
                        &prompt,
                        &metadata,
                        command_id.as_deref(),
                    )
                    .await
                    .map_err(|error| {
                        StartRunError::Http(
                            StatusCode::SERVICE_UNAVAILABLE,
                            json!({"error": format!("Could not persist the prompt: {error}")}),
                        )
                    })?;
                if inserted {
                    let input = RunInput {
                        id: input_id,
                        text: prompt,
                        images: Vec::new(),
                    };
                    match delivery {
                        Delivery::Steer => {
                            state.runs.steer(&chat_id, input);
                        }
                        Delivery::Queue => {
                            state.runs.follow_up(&chat_id, input);
                        }
                    }
                }
                let run_id = state.runs.run_id(&chat_id).unwrap_or_default();
                let current_seq = latest_seq(&state.harness_root, &chat_id);
                return Ok(AdmissionReceipt {
                    chat_id,
                    run_id,
                    after_seq: current_seq,
                    route_warning,
                    agent_hash: agent.definition_hash.clone(),
                    agent_changed,
                });
            }
            let run_id = state.runs.run_id(&chat_id);
            let current_seq = latest_seq(&state.harness_root, &chat_id);
            return Err(StartRunError::AlreadyRunning {
                chat_id,
                run_id,
                current_seq,
            });
        }
        Err(ClaimError::CommandMismatch) => {
            return Err(StartRunError::Http(
                StatusCode::CONFLICT,
                json!({
                    "error": "This command_id was already used with a different payload.",
                    "code": "command_conflict",
                }),
            ));
        }
        Err(ClaimError::CommandAbandoned(_)) => {
            return Err(StartRunError::Http(
                StatusCode::CONFLICT,
                json!({
                    "error": "This command was accepted but its run never started. Send the message again with a new command_id.",
                    "code": "command_abandoned",
                    "retryable": true,
                }),
            ));
        }
        Err(ClaimError::Limit { max }) => {
            let running = state.runs.running_count();
            return Err(StartRunError::Http(
                StatusCode::TOO_MANY_REQUESTS,
                json!({
                    "error": format!(
                        "Stark is already running {running} session(s) (limit {max}). Wait for one to finish or raise STARK_MAX_CONCURRENT_RUNS."
                    ),
                    "busy": true,
                    "running": running,
                    "limit": max,
                }),
            ));
        }
        Err(error) => {
            let status = match &error {
                ClaimError::Limit { .. } => StatusCode::TOO_MANY_REQUESTS,
                ClaimError::ShuttingDown | ClaimError::Ledger(_) => StatusCode::SERVICE_UNAVAILABLE,
                ClaimError::AlreadyRunning
                | ClaimError::Replay(_)
                | ClaimError::CommandMismatch
                | ClaimError::CommandAbandoned(_) => StatusCode::CONFLICT,
            };
            return Err(StartRunError::Http(
                status,
                json!({"error": error.message()}),
            ));
        }
    }
    let prompt_id = if let Some(command_id) = command_id.as_deref() {
        state
            .store
            .input_by_command(&chat_id, command_id)
            .await
            .ok()
            .flatten()
            .map(|input| input.id)
    } else {
        None
    }
    .or_else(|| {
        request
            .id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
    })
    .unwrap_or_else(next_input_id);
    let input_metadata = json!({
        "workspace_id": &workspace_id,
        "workspace_path": workspace.to_string_lossy(),
        "agent": &agent.key,
        "model": &model,
        "temperature": request.temperature,
        "attachments": &request.attachments,
    });
    if let Err(error) = state
        .store
        .admit_input(
            &chat_id,
            &prompt_id,
            "prompt",
            request.delivery.unwrap_or(Delivery::Steer).as_str(),
            &prompt,
            &input_metadata,
            command_id.as_deref(),
        )
        .await
    {
        state.runs.finish(&chat_id, None);
        return Err(StartRunError::Http(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": format!("Could not persist the prompt: {error}")}),
        ));
    }
    let checkpoint = Checkpoint::begin_with_run_id(&chat_id, &workspace, run_id.clone());
    checkpoint.set_prompt_id(&prompt_id);

    if workspace != state.harness_root {
        let checkpoint = checkpoint.clone();
        let _ = tokio::task::spawn_blocking(move || checkpoint.snapshot_all()).await;
    }

    let target = RunTarget {
        chat_id: chat_id.clone(),
        workspace_id,
        workspace,
        scope: agent.key.to_string(),
        role: Some(agent.display.to_string()),
        model,
        temperature: request.temperature,
        depth: 0,
        agent_id: None,
        effective: effective.clone(),
    };
    // Image attachments (uploads, voice screen frames) ride the opening user
    // message as real vision parts; the text note in the prompt stays for
    // context. Images are one-shot: never persisted into chat history.
    let upload_root = state.harness_root.join(".deep_agents").join("uploads");
    let screen_root = state.harness_root.join(".deep_agents").join("live_screen");
    let run_images: Vec<ImagePart> =
        stark_tools::collect_inline_images(&[upload_root, screen_root], &request.attachments)
            .into_iter()
            .map(|image| ImagePart {
                url: image.data_url(),
                note: image.name,
            })
            .collect();
    let root_access = agent_access_for(&agent, 0, false);
    // Ensure the root agent exists before the run so status transitions are
    // visible in the tree for the whole run.
    let target = ensure_root_agent(state, target, root_access.as_str()).await;
    let ctx = RunContext {
        group: None,
        chat_id: target.chat_id.clone(),
        workspace_id: target.workspace_id.clone(),
        workspace: target.workspace.clone(),
        role: target.role.clone(),
        scope: target.scope.clone(),
        depth: target.depth,
        file_access: root_access,
        model: target.model.clone(),
        temperature: target.temperature,
        images: run_images,
        provider: provider.clone(),
        store: state.store.clone(),
        questions: state.questions.clone(),
        tx: tx.clone(),
        latest: latest.clone(),
        steering,
        follow_up,
        checkpoint: Some(checkpoint.clone()),
        cancel,
        config: Some(effective.clone()),
        on_job_done: Some(job_hook(state.clone(), target)),
        permission_asker: Some(state.permissions.clone()),
    };

    let manager = state.runs.clone();
    let done_tx = tx.clone();
    let canvas_state = state.clone();
    let canvas_chat = chat_id.clone();
    let status_state = state.clone();
    let status_chat = chat_id.clone();
    let prompt_for_run = prompt;
    // Finalize the checkpoint inside the run future; the supervisor owns the
    // terminal ordering after it resolves.
    let run = async move {
        let result = run_agent(ctx, prompt_for_run).await;
        checkpoint.finalize();
        result
    };
    RunSupervisor::new(manager, chat_id, done_tx).spawn(
        run,
        latest,
        move |terminal| {
            Box::pin(async move {
                finish_agent_status(
                    &status_state,
                    &status_chat,
                    terminal.status.as_str(),
                    &terminal.report,
                    &terminal.usage,
                )
                .await;
            })
        },
        move |terminal| {
            spawn_canvas_notification(
                canvas_state,
                canvas_chat,
                terminal.report,
                terminal.status.as_str(),
            );
        },
    );

    // The run future is live and its checkpoint exists, so a retry may now
    // replay this receipt. A crash before this line leaves the command pending
    // and startup recovery settles it from the checkpoint.
    if let Some(command_id) = command_id.as_deref()
        && let Err(error) = state.runs.admit_command(&started.chat_id, command_id)
    {
        tracing::warn!("could not mark command admitted: {}", error.message());
    }

    Ok(started)
}

/// Settle commands recorded before a restart.
///
/// The checkpoint manifest is the durable receipt that the run future was
/// created. A pending command with a manifest is admitted and replays its
/// original `202`; one without a manifest never started, so it is abandoned
/// and the chat gets a visible error instead of a dead run id.
async fn recover_command_admissions(state: &ServerState) {
    for command in state.runs.pending_commands() {
        if command_started(state, &command.receipt).await {
            if let Err(error) = state
                .runs
                .admit_command(&command.chat_id, &command.command_id)
            {
                tracing::warn!(
                    chat_id = %command.chat_id,
                    command_id = %command.command_id,
                    "could not mark recovered command admitted: {}",
                    error.message()
                );
            }
            tracing::info!(
                chat_id = %command.chat_id,
                run_id = %command.receipt.run_id,
                "recovered admitted command"
            );
            continue;
        }
        // The inbox row is the journaled request. A queued row is resumed by
        // `inbox_loop`, which marks the command admitted once the run starts.
        match state
            .store
            .input_by_command(&command.chat_id, &command.command_id)
            .await
        {
            Ok(Some(input)) if input.status == "queued" || input.status == "delivering" => {
                tracing::info!(
                    chat_id = %command.chat_id,
                    command_id = %command.command_id,
                    inbox_id = %input.id,
                    "command has a queued inbox row; resuming through the inbox loop"
                );
                continue;
            }
            Ok(Some(input)) if input.status == "delivered" => {
                let _ = state
                    .runs
                    .admit_command(&command.chat_id, &command.command_id);
                continue;
            }
            _ => {}
        }
        let _ = state
            .runs
            .abandon_command(&command.chat_id, &command.command_id);
        tracing::warn!(
            chat_id = %command.chat_id,
            command_id = %command.command_id,
            "abandoned a command whose run never started"
        );
        let _ = state
            .store
            .append_message(
                &command.chat_id,
                "error",
                "A previous message was accepted but its run never started. Send it again.",
                false,
            )
            .await;
    }
}

async fn command_started(state: &ServerState, receipt: &AdmissionReceipt) -> bool {
    let workspace = state
        .store
        .chat_workspace_path(&receipt.chat_id)
        .await
        .ok()
        .flatten()
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state.harness_root.clone());
    let manifest = |root: &std::path::Path| {
        root.join(".deep_agents")
            .join("snapshots")
            .join(&receipt.chat_id)
            .join(&receipt.run_id)
            .join("manifest.json")
            .is_file()
    };
    manifest(&workspace) || manifest(&state.harness_root)
}

async fn run_command_handler(
    State(state): State<ServerState>,
    Path(chat_id): Path<String>,
    Json(mut request): Json<RunCommand>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    if chat_id.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "chat_id is required"})),
        ));
    }
    request.chat_id = chat_id;
    let message_id = request.id.clone();
    let delivery = request.delivery;
    let started = start_run(&state, request)
        .await
        .map_err(StartRunError::into_http)?;
    let mut body = json!({
        "accepted": true,
        "chat_id": started.chat_id,
        "run_id": started.run_id,
        "after_seq": started.after_seq,
        "route_warning": started.route_warning,
        "agent_hash": started.agent_hash,
        "agent_changed": started.agent_changed,
    });
    if let Some(message_id) = message_id {
        body["message_id"] = json!(message_id);
    }
    if let Some(delivery) = delivery {
        body["delivery"] = json!(delivery);
    }
    Ok((StatusCode::ACCEPTED, Json(body)))
}

fn job_hook(state: ServerState, target: RunTarget) -> stark_core::JobDoneHook {
    Arc::new(move |message| {
        // Mirrors upstream `CodeModeAgents.isStopping` guard
        // (`subagent-report.ts:92-99`): a stopped session's late settlement
        // must not report to its parent and wake it back up.
        if is_stopping(&target.chat_id) {
            return;
        }
        let state = state.clone();
        let target = target.clone();
        tokio::spawn(async move {
            if is_stopping(&target.chat_id) {
                return;
            }
            let _ = spawn_follow_up_run(state, target, message).await;
        });
    })
}

/// OpenCode's `SessionRestart` Code Mode branch: scripts whose handoff
/// saved a snapshot resume in the new process and report their real
/// result; every other script still running when the server stopped
/// becomes `Interrupted by server restart.`, and a finished script whose
/// notice never reached the session is delivered once.
async fn deliver_code_mode_restart_notices(state: ServerState) {
    for job in stark_tools::recover_resumable_code_mode_jobs(&state.harness_root) {
        let resume_state = state.clone();
        tokio::spawn(async move {
            resume_suspended_code_mode_job(resume_state, job).await;
        });
    }
    let notices = stark_tools::recover_code_mode_notices(&state.harness_root);
    for notice in notices {
        deliver_code_mode_notice(&state, &notice.job_id, &notice.chat_id, &notice.message).await;
    }
}

async fn resume_suspended_code_mode_job(state: ServerState, job: stark_tools::CodeModeJobInfo) {
    let job_id = job.id.clone();
    let chat_id = job.chat_id.clone();
    match stark_tools::resume_code_mode_job_and_finish(&state.harness_root, &job).await {
        Ok(Some(message)) => {
            deliver_code_mode_notice(&state, &job_id, &chat_id, &message).await;
        }
        Ok(None) => {
            tracing::info!("Code Mode job {job_id} suspended again; left running");
        }
        Err(message) => {
            deliver_code_mode_notice(&state, &job_id, &chat_id, &message).await;
        }
    }
}

async fn deliver_code_mode_notice(state: &ServerState, job_id: &str, chat_id: &str, message: &str) {
    let chat = match state.store.get_chat(chat_id).await {
        Ok(Some(chat)) => chat,
        _ => return,
    };
    let target = match canvas_target(state, &chat) {
        Ok(target) => target,
        Err(error) => {
            tracing::warn!("Code Mode restart notice for {} dropped: {error}", job_id);
            stark_tools::acknowledge_code_mode_notice(&state.harness_root, job_id);
            return;
        }
    };
    let input = RunInput {
        id: stark_tools::code_mode_notice_id(job_id),
        text: message.to_string(),
        images: Vec::new(),
    };
    let outcome = enqueue_follow_up(
        state,
        &target,
        input,
        "notice",
        Delivery::Queue,
        json!({"kind": "code_mode_restart", "job_id": job_id}),
    )
    .await;
    match outcome {
        FollowUpOutcome::Admitted
        | FollowUpOutcome::Attached
        | FollowUpOutcome::Queued
        | FollowUpOutcome::Rejected => {
            stark_tools::acknowledge_code_mode_notice(&state.harness_root, job_id);
            tracing::info!("delivered Code Mode restart notice for {}", job_id);
        }
        FollowUpOutcome::Stopped => {
            tracing::warn!("Code Mode restart notice for {} left queued", job_id);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FollowUpOutcome {
    /// A new run was admitted.
    Admitted,
    /// A live run on the same chat took the input into its steer/follow-up queue.
    Attached,
    /// The durable inbox row exists; no run is live, so the inbox loop will
    /// start one. The caller may treat this as accepted.
    Queued,
    /// Admission is closed for shutdown. The row is still durable.
    Stopped,
    /// The target no longer exists.
    Rejected,
}

/// Admit one follow-up/notice to the durable inbox, then attach it to a live
/// run or start a run from it. The row is written before any claim, so a crash
/// or a full run cap leaves work for the inbox loop instead of losing it.
async fn enqueue_follow_up(
    state: &ServerState,
    target: &RunTarget,
    input: RunInput,
    kind: &str,
    delivery: Delivery,
    metadata: Value,
) -> FollowUpOutcome {
    let inserted = match state
        .store
        .admit_input(
            &target.chat_id,
            &input.id,
            kind,
            delivery.as_str(),
            &input.text,
            &metadata,
            None,
        )
        .await
    {
        Ok(inserted) => inserted,
        Err(error) => {
            tracing::warn!(chat_id = %target.chat_id, "could not admit follow-up: {error}");
            let store = state.store.clone();
            let chat_id = target.chat_id.clone();
            tokio::spawn(async move {
                let _ = store
                    .append_message(
                        &chat_id,
                        "error",
                        &format!("Could not save input: {error}"),
                        false,
                    )
                    .await;
            });
            return FollowUpOutcome::Rejected;
        }
    };
    if !inserted {
        // The deterministic row already exists: a retry of the same notice or
        // schedule occurrence must not attach a second copy.
        return FollowUpOutcome::Queued;
    }
    if state.runs.is_running(&target.chat_id) {
        let attached = match delivery {
            Delivery::Steer => state.runs.steer(&target.chat_id, input.clone()),
            Delivery::Queue => state.runs.follow_up(&target.chat_id, input.clone()),
        };
        if attached {
            return FollowUpOutcome::Attached;
        }
    }
    match spawn_follow_up_run_input(state.clone(), target, input, delivery) {
        FollowUpOutcome::Admitted => FollowUpOutcome::Admitted,
        FollowUpOutcome::Attached => FollowUpOutcome::Attached,
        // The row is durable and the inbox loop will start it when a slot frees.
        FollowUpOutcome::Queued => FollowUpOutcome::Queued,
        FollowUpOutcome::Stopped => FollowUpOutcome::Stopped,
        FollowUpOutcome::Rejected => FollowUpOutcome::Rejected,
    }
}

async fn spawn_follow_up_run(
    state: ServerState,
    target: RunTarget,
    message: String,
) -> FollowUpOutcome {
    let input = RunInput {
        id: next_input_id(),
        text: message,
        images: Vec::new(),
    };
    enqueue_follow_up(&state, &target, input, "notice", Delivery::Queue, json!({})).await
}

/// Start a run from an already-admitted inbox row. The checkpoint remembers
/// the row id, so `run_agent` writes the user message with that id and marks
/// the row delivered in one transaction.
fn spawn_follow_up_run_input(
    state: ServerState,
    target: &RunTarget,
    input: RunInput,
    delivery: Delivery,
) -> FollowUpOutcome {
    // Re-resolve on every follow-up so config edits apply without waiting for
    // a new chat. A deleted custom agent is an explicit error, never a silent
    // fallback to a more privileged built-in.
    let runtime = match agent_registry(&state).get(&target.scope).cloned() {
        Some(agent) => agent,
        None => {
            let store = state.store.clone();
            let chat_id = target.chat_id.clone();
            let scope = target.scope.clone();
            let input_id = input.id.clone();
            tokio::spawn(async move {
                let _ = store.cancel_input(&input_id).await;
                let _ = store
                    .append_message(
                        &chat_id,
                        "error",
                        &format!(
                            "Agent '{scope}' no longer exists. Pick another agent to continue."
                        ),
                        false,
                    )
                    .await;
            });
            return FollowUpOutcome::Rejected;
        }
    };
    let mut target = target.clone();
    target.model = runtime.model.clone();
    target.effective = Arc::new(runtime);
    let (tx, _) = broadcast::channel(RUN_EVENT_CAPACITY);
    let cancel = CancellationToken::new();
    let steering = Arc::new(Mutex::new(VecDeque::new()));
    let follow_up = Arc::new(Mutex::new(VecDeque::new()));
    let run_id = Checkpoint::next_run_id();
    let latest = Arc::new(Mutex::new(None));
    if let Err(error) = state.runs.claim(
        &target.chat_id,
        RunClaim {
            run_id: run_id.clone(),
            latest: latest.clone(),
            cancel: cancel.clone(),
            tx: tx.clone(),
            steering: steering.clone(),
            follow_up: follow_up.clone(),
            workspace_path: target.workspace.to_string_lossy().to_string(),
            command: None,
        },
    ) {
        return match error {
            ClaimError::AlreadyRunning => {
                let attached = match delivery {
                    Delivery::Steer => state.runs.steer(&target.chat_id, input),
                    Delivery::Queue => state.runs.follow_up(&target.chat_id, input),
                };
                if attached {
                    FollowUpOutcome::Attached
                } else {
                    FollowUpOutcome::Queued
                }
            }
            ClaimError::ShuttingDown => FollowUpOutcome::Stopped,
            ClaimError::Limit { .. } | ClaimError::Ledger(_) => FollowUpOutcome::Queued,
            ClaimError::Replay(_)
            | ClaimError::CommandMismatch
            | ClaimError::CommandAbandoned(_) => FollowUpOutcome::Rejected,
        };
    }

    let state = state.clone();
    let checkpoint = Checkpoint::begin_with_run_id(&target.chat_id, &target.workspace, run_id);
    checkpoint.set_prompt_id(&input.id);
    let message = input.text;
    let follow_access =
        agent_access_for(&target.effective, target.depth, target.agent_id.is_some());
    let ctx = RunContext {
        group: None,
        chat_id: target.chat_id.clone(),
        workspace_id: target.workspace_id.clone(),
        workspace: target.workspace.clone(),
        role: target.role.clone(),
        scope: target.scope.clone(),
        depth: target.depth,
        file_access: follow_access,
        model: target.model.clone(),
        temperature: target.temperature,
        images: input
            .images
            .iter()
            .map(|image| ImagePart {
                url: image.url.clone(),
                note: image.note.clone(),
            })
            .collect(),
        provider: state.provider_for(&target.effective),
        store: state.store.clone(),
        questions: state.questions.clone(),
        tx: tx.clone(),
        latest: latest.clone(),
        steering,
        follow_up,
        checkpoint: Some(checkpoint.clone()),
        cancel,
        config: Some(target.effective.clone()),
        on_job_done: Some(job_hook(state.clone(), target.clone())),
        permission_asker: Some(state.permissions.clone()),
    };
    let manager = state.runs.clone();
    let done_tx = tx.clone();
    let chat_id = target.chat_id.clone();
    let canvas_state = state.clone();
    let canvas_chat = target.chat_id.clone();
    let status_state = state.clone();
    let status_chat = target.chat_id.clone();
    {
        let state = state.clone();
        let chat_id = target.chat_id.clone();
        tokio::spawn(async move {
            mark_agent_status(&state, &chat_id, "running").await;
        });
    }
    tokio::spawn(async move {
        let result = run_agent(ctx, message).await;
        checkpoint.finalize();
        let error = result.as_ref().err().map(ToString::to_string);
        let final_state = latest.lock().ok().and_then(|guard| guard.clone());
        let status = if error.is_some() {
            "error"
        } else if final_state
            .as_ref()
            .is_some_and(|state| state.active_node == "aborted")
        {
            "aborted"
        } else {
            "complete"
        };
        let report = final_state
            .as_ref()
            .and_then(|state| state.outputs.get("agent_report"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let usage = final_state
            .as_ref()
            .map(|state| serde_json::to_value(&state.token_usage).unwrap_or_else(|_| json!({})))
            .unwrap_or_else(|| json!({}));
        finish_agent_status(&status_state, &status_chat, status, &report, &usage).await;
        manager.finish(&chat_id, final_state);
        let _ = done_tx.send(ServerEvent::new(
            "done",
            json!({"status": status, "error": error}),
        ));
        spawn_canvas_notification(canvas_state, canvas_chat, report, status);
    });
    FollowUpOutcome::Admitted
}

async fn ensure_root_agent(state: &ServerState, target: RunTarget, access: &str) -> RunTarget {
    let Ok(store) = AgentStore::open(&state.harness_root).await else {
        return target;
    };
    let (kind, path) = if target.scope == "orchestrator" {
        ("orchestrator", format!("orchestrator:{}", target.chat_id))
    } else {
        ("workspace", format!("root:{}", target.chat_id))
    };
    let agent_id = match store.by_chat(&target.chat_id).await {
        Ok(Some(agent)) => {
            let _ = store.set_status(&agent.id, "running", true).await;
            let _ = store.set_access(&agent.id, access).await;
            Some(agent.id)
        }
        _ => match store
            .create_agent(
                kind,
                &path,
                None,
                &target.chat_id,
                &target.workspace_id,
                &target.scope,
                target.role.as_deref().unwrap_or("Agent"),
                "",
                &target.model,
                0,
            )
            .await
        {
            Ok(agent) => {
                let _ = store.set_status(&agent.id, "running", true).await;
                let _ = store.set_access(&agent.id, access).await;
                Some(agent.id)
            }
            Err(_) => None,
        },
    };
    RunTarget { agent_id, ..target }
}

async fn finish_agent_status(
    state: &ServerState,
    chat_id: &str,
    run_status: &str,
    report: &str,
    usage: &Value,
) {
    let agent_status = match run_status {
        "complete" => "completed",
        "aborted" => "cancelled",
        _ => "failed",
    };
    let Ok(store) = AgentStore::open(&state.harness_root).await else {
        return;
    };
    let Ok(Some(agent)) = store.by_chat(chat_id).await else {
        return;
    };
    let _ = store
        .finish(&agent.id, agent_status, report, usage.clone())
        .await;
}

async fn mark_agent_status(state: &ServerState, chat_id: &str, status: &str) {
    let Ok(store) = AgentStore::open(&state.harness_root).await else {
        return;
    };
    if let Ok(Some(agent)) = store.by_chat(chat_id).await {
        let _ = store
            .set_status(&agent.id, status, status == "running")
            .await;
    }
}

fn spawn_canvas_notification(state: ServerState, chat_id: String, report: String, status: &str) {
    let status = status.to_string();
    tokio::spawn(async move {
        let _ =
            stark_core::canvas::notify_run_finished(&state.store, &chat_id, &report, &status).await;
    });
}

fn rollout_event(line: &stark_store::rollout::RolloutLine) -> (&'static str, String) {
    use stark_store::rollout::{EventMsgPayload, ResponseItemPayload, RolloutItem};
    match &line.item {
        RolloutItem::ResponseItem { payload, metadata } => match payload {
            ResponseItemPayload::Message { role, content, .. } => {
                let text = match content {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                if role == "system"
                    && metadata
                        .as_ref()
                        .and_then(|meta| meta.get("notice"))
                        .and_then(Value::as_str)
                        == Some("instructions")
                {
                    // Legacy pre-delta records replay with an empty
                    // delta object (never null); empty text is
                    // omitted like upstream initial observations.
                    let delta = metadata
                        .as_ref()
                        .and_then(|meta| meta.get("instructionDelta"))
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    let mut data = json!({"delta": delta});
                    if !text.is_empty() {
                        data["text"] = json!(text);
                    }
                    ("session.instructions.updated", data.to_string())
                } else {
                    ("delta", json!({"kind": "text", "role": role, "text": text}).to_string())
                }
            }
            ResponseItemPayload::Reasoning { summary, .. } => {
                let text = summary.first().map(|entry| entry.text.clone()).unwrap_or_default();
                ("delta", json!({"kind": "reasoning", "text": text}).to_string())
            }
            ResponseItemPayload::FunctionCall { call_id, name, arguments, .. } => (
                "delta",
                json!({"kind": "tool_started", "tool": name, "id": call_id, "args": arguments}).to_string(),
            ),
            ResponseItemPayload::FunctionCallOutput { call_id, name, output, is_error } => (
                "delta",
                json!({"kind": "tool_finished", "tool": name, "id": call_id, "ok": !is_error, "preview": output.chars().take(300).collect::<String>()}).to_string(),
            ),
        },
        RolloutItem::EventMsg { payload } => match payload {
            EventMsgPayload::Error { message, .. } => ("error", json!({"message": message}).to_string()),
            EventMsgPayload::Warning { message } => ("warning", json!({"message": message}).to_string()),
            EventMsgPayload::AgentContext { agent_key, agent_hash } => (
                "agent_context",
                json!({"agent_key": agent_key, "agent_hash": agent_hash}).to_string(),
            ),
            EventMsgPayload::AgentSwitched { agent, previous } => (
                "agent_switched",
                json!({"agent": agent, "previous": previous}).to_string(),
            ),
            EventMsgPayload::ModelSwitched { model, previous } => (
                "model_switched",
                json!({"model": model, "previous": previous}).to_string(),
            ),
            EventMsgPayload::LocationSwitched {
                directory,
                project_id,
                previous_directory: _,
                previous_project_id: _,
            } => {
                let mut data = json!({"location": {"directory": directory}});
                if let Some(project_id) = project_id {
                    data["projectID"] = json!(project_id);
                }
                ("session.moved", data.to_string())
            }
            EventMsgPayload::Synthetic {
                text,
                description,
                metadata,
            } => {
                let mut data = json!({"text": text});
                if let Some(description) = description {
                    data["description"] = json!(description);
                }
                if let Some(metadata) = metadata {
                    data["metadata"] = json!(metadata);
                }
                ("session.synthetic", data.to_string())
            }
            EventMsgPayload::Skill { skill, name, text } => (
                "session.skill.activated",
                json!({"id": skill, "name": name, "text": text}).to_string(),
            ),
            EventMsgPayload::ShellStarted {
                shell_id,
                command,
                status,
                info,
                ..
            } => (
                "session.shell.started",
                json!({
                    "shell": info.clone().unwrap_or_else(|| json!({
                        "id": shell_id, "command": command, "status": status,
                    })),
                })
                .to_string(),
            ),
            EventMsgPayload::ShellEnded {
                shell_id,
                status,
                exit,
                output,
                truncated,
                output_cursor,
                output_size,
                info,
            } => {
                let mut shell = info.clone().unwrap_or_else(|| {
                    let mut shell = json!({"id": shell_id, "status": status});
                    if let Some(exit) = exit {
                        shell["exit"] = json!(exit);
                    }
                    shell
                });
                if info.is_none() && exit.is_none() {
                    let _ = shell.as_object_mut().map(|object| object.remove("exit"));
                }
                let mut data = json!({"shell": shell});
                if let Some(output) = output {
                    let size = output_size.unwrap_or(output.len() as i64);
                    data["output"] = json!({
                        "output": output,
                        "cursor": output_cursor.unwrap_or(size),
                        "size": size,
                        "truncated": truncated,
                    });
                }
                ("session.shell.ended", data.to_string())
            }
            EventMsgPayload::InstructionsUpdated { delta } => (
                "session.instructions.updated",
                json!({"delta": delta}).to_string(),
            ),
            EventMsgPayload::Idle { outcome, error } => {
                let event_type = match outcome {
                    stark_store::rollout::IdleOutcome::Succeeded => "session.execution.succeeded",
                    stark_store::rollout::IdleOutcome::Failed => "session.execution.failed",
                    stark_store::rollout::IdleOutcome::Interrupted => {
                        "session.execution.interrupted"
                    }
                };
                let error_value = error
                    .as_ref()
                    .map(|error| stark_store::rollout::session_error_value(error));
                (
                    event_type,
                    json!({"outcome": outcome, "error": error_value}).to_string(),
                )
            }
            EventMsgPayload::TurnStarted { turn_id, .. } => ("turn_started", json!({"turn_id": turn_id}).to_string()),
            EventMsgPayload::TurnComplete { turn_id, error, last_agent_message, .. } => (
                "turn_complete",
                json!({"turn_id": turn_id, "error": error, "last_message": last_agent_message}).to_string(),
            ),
            EventMsgPayload::TurnAborted { turn_id, reason, error, .. } => (
                "turn_aborted",
                json!({"turn_id": turn_id, "reason": reason, "error": error}).to_string(),
            ),
        },
        RolloutItem::TokenUsageRecord { payload } => (
            "delta",
            json!({"kind": "usage", "input": payload.input_tokens, "output": payload.output_tokens}).to_string(),
        ),
        RolloutItem::Compacted { payload } => match payload.status.as_str() {
            "running" => (
                "session.compaction.started",
                json!({"reason": payload.reason}).to_string(),
            ),
            "failed" => {
                let mut data = json!({"reason": payload.reason});
                data["error"] = json!(payload.error.as_ref().map_or_else(
                    || json!({"type": "unknown", "message": ""}),
                    |error| stark_store::rollout::session_error_value(error),
                ));
                if payload.input_tokens.is_some()
                    || payload.output_tokens.is_some()
                    || payload.reasoning_tokens.is_some()
                    || payload.cache_read_tokens.is_some()
                    || payload.cache_write_tokens.is_some()
                {
                    data["tokens"] = json!({
                        "input": payload.input_tokens.unwrap_or(0),
                        "output": payload.output_tokens.unwrap_or(0),
                        "reasoning": payload.reasoning_tokens.unwrap_or(0),
                        "cache": {
                            "read": payload.cache_read_tokens.unwrap_or(0),
                            "write": payload.cache_write_tokens.unwrap_or(0),
                        },
                    });
                }
                ("session.compaction.failed", data.to_string())
            }
            _ => {
                let mut data = json!({"reason": payload.reason, "text": payload.summary});
                if let Some(model) = payload
                    .model
                    .as_deref()
                    .filter(|value| !value.is_empty())
                    .and_then(|value| session_model_ref(value, ""))
                    .filter(|reference| {
                        reference["providerID"]
                            .as_str()
                            .is_some_and(|provider| !provider.is_empty())
                    })
                {
                    data["model"] = model;
                }
                if payload.input_tokens.is_some()
                    || payload.output_tokens.is_some()
                    || payload.reasoning_tokens.is_some()
                    || payload.cache_read_tokens.is_some()
                    || payload.cache_write_tokens.is_some()
                {
                    data["tokens"] = json!({
                        "input": payload.input_tokens.unwrap_or(0),
                        "output": payload.output_tokens.unwrap_or(0),
                        "reasoning": payload.reasoning_tokens.unwrap_or(0),
                        "cache": {
                            "read": payload.cache_read_tokens.unwrap_or(0),
                            "write": payload.cache_write_tokens.unwrap_or(0),
                        },
                    });
                }
                ("session.compaction.ended", data.to_string())
            }
        },
        RolloutItem::SessionMeta { .. } | RolloutItem::TurnContext { .. } => {
            ("state", json!({"kind": "rollout", "ordinal": line.ordinal}).to_string())
        }
    }
}

fn sse_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers
}

fn opencode_event_value(event: ServerEvent) -> Value {
    json!({
        "id": event.id,
        "type": event.event,
        "created": event.created,
        "data": event.data,
    })
}

fn opencode_frame(value: Value) -> Event {
    Event::default().data(value.to_string())
}

fn opencode_sse_response(stream: SseStream) -> Response {
    (
        sse_headers(),
        Sse::new(stream).keep_alive(KeepAlive::new().interval(SSE_HEARTBEAT).text("heartbeat")),
    )
        .into_response()
}

fn parse_types(raw: Option<&str>) -> Option<Arc<HashSet<String>>> {
    let raw = raw?;
    let types: HashSet<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect();
    (!types.is_empty()).then(|| Arc::new(types))
}

fn query_flag(raw: Option<&str>) -> bool {
    raw.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

#[derive(Debug, Deserialize, Default)]
struct EventFeedQuery {
    #[serde(default)]
    types: Option<String>,
}

fn connected_event(chat_id: &str, running: bool, seq: u64, run_id: Option<&str>) -> Value {
    let mut data = json!({
        "chat_id": chat_id,
        // Spaces subscribe addresses streams by this id (upstream reads
        // it from server.connected on the global event stream).
        "stream_id": chat_id,
        "running": running,
        "seq": seq,
    });
    if let Some(run_id) = run_id {
        data["run_id"] = json!(run_id);
    }
    opencode_event_value(ServerEvent::new("server.connected", data))
}

async fn chat_events_handler(
    State(state): State<ServerState>,
    Path(chat_id): Path<String>,
    Query(query): Query<EventFeedQuery>,
) -> Response {
    // Subscribe before reading the watermark. Events emitted between the
    // subscription and the handshake stay buffered in the receiver; the
    // announced seq lets the client open the durable log without a gap.
    let attached = state.runs.attach(&chat_id);
    let child = if attached.is_none() {
        stark_core::subscribe_child_run(&chat_id)
    } else {
        None
    };
    let running = attached.is_some() || child.is_some();
    let run_id = attached
        .as_ref()
        .map(|attachment| attachment.run_id.clone());
    let seq = latest_seq(&state.harness_root, &chat_id);
    let connected = opencode_frame(connected_event(&chat_id, running, seq, run_id.as_deref()));
    let receiver = attached.map(|attachment| attachment.receiver).or(child);
    // Spaces stream (keyed by chat id): attach before streaming so a
    // subscribe right after server.connected finds the stream.
    let (space_rx, space_guard) = state.spaces.attach(&chat_id);
    let live = live_opencode_stream(
        receiver,
        space_rx,
        space_guard,
        parse_types(query.types.as_deref()),
    );
    let stream: SseStream = Box::pin(stream::iter(vec![Ok(connected)]).chain(live));
    opencode_sse_response(stream)
}

/// Filtering by `types` must never hide run lifecycle. A client that asked
/// for token deltas still needs `done`/errors to know when to stop.
fn is_lifecycle_event(event: &str) -> bool {
    matches!(
        event,
        "done"
            | "error"
            | "turn_started"
            | "turn_complete"
            | "turn_aborted"
            | "run.finished"
            | "session.execution.started"
            | "session.execution.succeeded"
            | "session.execution.failed"
            | "session.execution.interrupted"
            | "session.moved"
            | "session.compaction.started"
            | "session.compaction.ended"
            | "session.compaction.failed"
            | "session.shell.started"
            | "session.shell.ended"
            | "session.instructions.updated"
    )
}

fn live_opencode_stream(
    receiver: Option<broadcast::Receiver<ServerEvent>>,
    space_rx: broadcast::Receiver<ServerEvent>,
    _space_guard: space_store::SpaceStreamGuard,
    types: Option<Arc<HashSet<String>>>,
) -> SseStream {
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(SSE_SUBSCRIBER_CAPACITY);
    tokio::spawn(async move {
        // The guard unregisters the space stream when this task ends
        // (client disconnect closes `tx`; a closed run broadcast ends
        // the merged stream as before).
        let _guard = _space_guard;
        let mut receiver = receiver;
        let mut space_rx = Some(space_rx);
        loop {
            enum Src {
                Run(Result<ServerEvent, broadcast::error::RecvError>),
                Space(Result<ServerEvent, broadcast::error::RecvError>),
            }
            let received = tokio::select! {
                _ = tx.closed() => break,
                r = async {
                    match receiver.as_mut() {
                        Some(r) => r.recv().await,
                        None => std::future::pending().await,
                    }
                } => Src::Run(r),
                s = async {
                    match space_rx.as_mut() {
                        Some(r) => r.recv().await,
                        None => std::future::pending().await,
                    }
                } => Src::Space(s),
            };
            let event = match received {
                Src::Run(Ok(event)) | Src::Space(Ok(event)) => event,
                Src::Run(Err(broadcast::error::RecvError::Lagged(missed)))
                | Src::Space(Err(broadcast::error::RecvError::Lagged(missed))) => {
                    tracing::warn!(missed, "live SSE subscriber lagged; closing stream");
                    break;
                }
                Src::Run(Err(broadcast::error::RecvError::Closed)) => {
                    receiver = None;
                    if space_rx.is_none() {
                        break;
                    }
                    continue;
                }
                Src::Space(Err(broadcast::error::RecvError::Closed)) => {
                    space_rx = None;
                    if receiver.is_none() {
                        break;
                    }
                    continue;
                }
            };
            if let Some(types) = &types
                && !types.contains(&event.event)
                && !is_lifecycle_event(&event.event)
            {
                continue;
            }
            if tx
                .try_send(Ok(opencode_frame(opencode_event_value(event))))
                .is_err()
            {
                tracing::warn!(
                    capacity = SSE_SUBSCRIBER_CAPACITY,
                    "live SSE subscriber overflow; closing stream"
                );
                break;
            }
        }
    });
    Box::pin(ReceiverStream::new(rx))
}

#[derive(Debug, Deserialize, Default)]
struct ChatLogQuery {
    #[serde(default)]
    after: Option<u64>,
    #[serde(default)]
    follow: Option<String>,
    #[serde(default)]
    types: Option<String>,
}

fn log_sse_response(
    state: &ServerState,
    chat_id: String,
    query: &ChatLogQuery,
    types: Option<Arc<HashSet<String>>>,
    lifecycle_exempt: bool,
    canonical: bool,
    session_title: Option<String>,
) -> Response {
    let values = spawn_log_values(
        state.harness_root.clone(),
        chat_id,
        query.after,
        query_flag(query.follow.as_deref()),
        types,
        lifecycle_exempt,
        canonical,
        session_title,
    );
    let stream: SseStream =
        Box::pin(ReceiverStream::new(values).map(|value| Ok(opencode_frame(value))));
    opencode_sse_response(stream)
}

async fn chat_log_handler(
    State(state): State<ServerState>,
    Path(chat_id): Path<String>,
    Query(query): Query<ChatLogQuery>,
) -> Response {
    let types = parse_types(query.types.as_deref());
    log_sse_response(&state, chat_id, &query, types, true, false, None)
}

/// Upstream durable session event types the canonical log emits
/// (its `isDurableSessionEvent` filter over read-side remapped
/// rollout lines). Ephemeral deltas and user-message records have
/// no durable counterpart and are excluded.
const CANONICAL_DURABLE_TYPES: &[&str] = &[
    "session.created",
    "session.agent.selected",
    "session.model.selected",
    "session.moved",
    "session.execution.started",
    "session.execution.succeeded",
    "session.execution.failed",
    "session.execution.interrupted",
    "session.step.started",
    "session.step.first-token",
    "session.step.streamed",
    "session.step.ended",
    "session.step.failed",
    "session.text.started",
    "session.text.ended",
    "session.reasoning.started",
    "session.reasoning.ended",
    "session.tool.input.started",
    "session.tool.input.ended",
    "session.tool.called",
    "session.tool.success",
    "session.tool.failed",
    "session.usage.recorded",
    "session.instructions.updated",
    "session.synthetic",
    "session.skill.activated",
    "session.shell.started",
    "session.shell.ended",
    "session.compaction.started",
    "session.compaction.ended",
    "session.compaction.failed",
];

/// `GET /api/experimental/session/:sessionID/log` (upstream
/// `session.log`): durable event replay after an exclusive
/// sequence, `log.synced` marker, live follow when requested.
async fn session_log_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Query(query): Query<ChatLogQuery>,
) -> Response {
    let row = match tagged_session_row(&state, &session_id).await {
        Ok(row) => row,
        Err(response) => return *response,
    };
    let types = Arc::new(
        CANONICAL_DURABLE_TYPES
            .iter()
            .map(|kind| kind.to_string())
            .collect::<HashSet<String>>(),
    );
    let session_title = row["title"].as_str().map(str::to_string);
    log_sse_response(
        &state,
        session_id,
        &query,
        Some(types),
        false,
        true,
        session_title,
    )
}

/// Returns the event values in order: replay, `log.synced`, then live appends
/// when `follow` is set. Keeping this as values makes the replay/live handoff
/// testable without going through HTTP.
#[allow(clippy::too_many_arguments)]
fn spawn_log_values(
    harness_root: std::path::PathBuf,
    chat_id: String,
    after: Option<u64>,
    follow: bool,
    types: Option<Arc<HashSet<String>>>,
    lifecycle_exempt: bool,
    canonical: bool,
    session_title: Option<String>,
) -> mpsc::Receiver<Value> {
    let (tx, rx) = mpsc::channel::<Value>(64);
    let mut appends = stark_store::rollout::subscribe_appends();
    tokio::spawn(async move {
        let mut path = stark_store::rollout::find_rollout(&harness_root, &chat_id);
        let mut cursor = after;
        let lines = load_rollout_lines(path.as_ref()).await;
        let (sent, target) = send_log_values(
            &tx,
            &chat_id,
            &mut cursor,
            lines,
            &types,
            lifecycle_exempt,
            canonical,
            session_title.as_deref(),
        )
        .await;
        if !sent {
            return;
        }
        if tx.send(log_synced_value(&chat_id, target)).await.is_err() {
            return;
        }
        if !follow {
            return;
        }
        loop {
            let received = tokio::select! {
                _ = tx.closed() => break,
                received = appends.recv() => received,
            };
            match received {
                Ok(append) if append.chat_id == chat_id => {
                    if path.is_none() {
                        path = stark_store::rollout::find_rollout(&harness_root, &chat_id);
                    }
                    let lines = load_rollout_lines(path.as_ref()).await;
                    if !send_log_values(
                        &tx,
                        &chat_id,
                        &mut cursor,
                        lines,
                        &types,
                        lifecycle_exempt,
                        canonical,
                        session_title.as_deref(),
                    )
                    .await
                    .0
                    {
                        return;
                    }
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    tracing::warn!(
                        missed,
                        chat_id = %chat_id,
                        "durable log follower lagged; resyncing"
                    );
                    if path.is_none() {
                        path = stark_store::rollout::find_rollout(&harness_root, &chat_id);
                    }
                    let lines = load_rollout_lines(path.as_ref()).await;
                    if !send_log_values(
                        &tx,
                        &chat_id,
                        &mut cursor,
                        lines,
                        &types,
                        lifecycle_exempt,
                        canonical,
                        session_title.as_deref(),
                    )
                    .await
                    .0
                    {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    rx
}

async fn load_rollout_lines(
    path: Option<&std::path::PathBuf>,
) -> Vec<stark_store::rollout::RolloutLine> {
    let Some(path) = path.cloned() else {
        return Vec::new();
    };
    tokio::task::spawn_blocking(move || stark_store::rollout::read_rollout(&path))
        .await
        .unwrap_or_default()
}

fn max_ordinal(lines: &[stark_store::rollout::RolloutLine]) -> Option<u64> {
    lines.iter().filter_map(|line| line.ordinal).max()
}

#[allow(clippy::too_many_arguments)]
async fn send_log_values(
    tx: &mpsc::Sender<Value>,
    chat_id: &str,
    cursor: &mut Option<u64>,
    lines: Vec<stark_store::rollout::RolloutLine>,
    types: &Option<Arc<HashSet<String>>>,
    lifecycle_exempt: bool,
    canonical: bool,
    session_title: Option<&str>,
) -> (bool, Option<u64>) {
    if canonical {
        let (values, target) = canonical_log_values(chat_id, cursor, &lines, types, session_title);
        for value in values {
            if tx.send(value).await.is_err() {
                return (false, target);
            }
        }
        return (true, target);
    }
    let target = max_ordinal(&lines);
    for value in log_values(chat_id, cursor, lines, types, lifecycle_exempt) {
        if tx.send(value).await.is_err() {
            return (false, target);
        }
    }
    (true, target)
}

fn log_values(
    chat_id: &str,
    cursor: &mut Option<u64>,
    lines: Vec<stark_store::rollout::RolloutLine>,
    types: &Option<Arc<HashSet<String>>>,
    lifecycle_exempt: bool,
) -> Vec<Value> {
    let mut values = Vec::new();
    for line in lines {
        let Some(ordinal) = line.ordinal else {
            continue;
        };
        if cursor.is_some_and(|current| ordinal <= current) {
            continue;
        }
        let Some(value) = durable_event_value(chat_id, &line) else {
            continue;
        };
        let event_type = value.get("type").and_then(Value::as_str).unwrap_or("");
        *cursor = Some(cursor.map_or(ordinal, |current| current.max(ordinal)));
        if let Some(types) = types
            && !types.contains(event_type)
            && !(lifecycle_exempt && is_lifecycle_event(event_type))
        {
            continue;
        }
        values.push(value);
    }
    values
}

fn durable_event_value(chat_id: &str, line: &stark_store::rollout::RolloutLine) -> Option<Value> {
    let ordinal = line.ordinal?;
    let (event_type, data) = rollout_event(line);
    let mut data = serde_json::from_str(&data).unwrap_or(Value::String(data));
    // Upstream durable event payloads carry sessionID (Base).
    if let Some(object) = data.as_object_mut() {
        object
            .entry("sessionID".to_string())
            .or_insert_with(|| json!(chat_id));
    }
    Some(json!({
        "id": format!("evt_{chat_id}_{ordinal}"),
        "type": event_type,
        "created": line_created(line),
        "durable": {
            "aggregateID": chat_id,
            "seq": ordinal,
            // Upstream instructions.updated is durable v2.
            "version": if event_type == "session.instructions.updated" { 2 } else { 1 },
        },
        "data": data,
    }))
}

fn canonical_event_value(
    chat_id: &str,
    seq: u64,
    created: i64,
    event_type: &str,
    version: u32,
    mut data: Value,
) -> Value {
    if let Some(object) = data.as_object_mut() {
        object
            .entry("sessionID".to_string())
            .or_insert_with(|| json!(chat_id));
    }
    json!({
        "id": format!("evt_{chat_id}_{seq}"),
        "type": event_type,
        "created": created,
        "durable": {
            "aggregateID": chat_id,
            "seq": seq,
            "version": version,
        },
        "data": data,
    })
}

fn canonical_finish_value(raw: Option<&str>) -> (Value, Option<Value>) {
    let raw_value = raw.map(|value| json!(value));
    match raw {
        Some("stop" | "end") => (json!("stop"), raw_value),
        Some("length" | "model_context_window_exceeded") => (json!("length"), raw_value),
        Some("tool_calls" | "function_call") => (json!("tool-calls"), raw_value),
        Some("content_filter" | "sensitive") => (json!("content-filter"), raw_value),
        Some(_) => (json!("unknown"), raw_value),
        None => (json!("unknown"), None),
    }
}

fn canonical_model_ref(model: &str, previous: &Option<String>) -> (Value, Option<Value>) {
    let convert = |value: &str| {
        session_model_ref(value, "").unwrap_or_else(|| json!({"providerID": "", "id": value}))
    };
    (convert(model), previous.as_ref().map(|prev| convert(prev)))
}

/// Reconstructs one assistant step's durable event sequence from
/// its projected final message (started/first-token, per-part
/// started+ended, streamed, tool called+terminal, ended). Deltas
/// are ephemeral upstream and absent from the durable log.
#[derive(Default)]
struct CanonicalLogState {
    current_agent: Option<String>,
    last_model: Option<Value>,
    pending_reasoning: Vec<Value>,
    emitted_steps: std::collections::HashSet<String>,
    usage_queue: std::collections::VecDeque<(u64, u64, u64, u64, f64)>,
    in_compaction: bool,
    compaction_usage: Option<(u64, u64, u64, u64, f64)>,
    pending_ended: Option<(u64, i64, String, u32, Value)>,
}

/// Reconstructs one assistant step's durable event sequence from
/// its projected final message (started/first-token, per-part
/// started+ended, streamed, tool called+terminal, ended/failed).
/// Deltas are ephemeral upstream and absent from the durable log.
/// `usage` is the queued run-step usage tuple (miss, visible
/// output, reasoning, cache-read, cost) when one preceded the
/// assistant record; otherwise projected tokens are converted.
fn canonical_step_for_message(
    message: &Value,
    stop_reason: Option<&str>,
    agent: Option<&str>,
    model: Option<&Value>,
    prefix_reasoning: Vec<Value>,
    usage: Option<(u64, u64, u64, u64, f64)>,
) -> Vec<(String, u32, Value)> {
    let mut events: Vec<(String, u32, Value)> = Vec::new();
    let message_id = message["id"].as_str().unwrap_or_default().to_string();
    let mut started = json!({"assistantMessageID": message_id});
    let agent_value = agent
        .map(str::to_string)
        .or_else(|| message["agent"].as_str().map(str::to_string));
    if let Some(agent) = agent_value {
        started["agent"] = json!(agent);
    }
    if let Some(model) = model {
        started["model"] = model.clone();
    }
    started["started"] = json!(message["time"]["created"].as_i64().unwrap_or(0));
    events.push(("session.step.started".into(), 1, started));
    let mut content: Vec<Value> = prefix_reasoning;
    if let Some(parts) = message["content"].as_array() {
        content.extend(parts.iter().cloned());
    }
    if !content.is_empty() {
        events.push((
            "session.step.first-token".into(),
            1,
            json!({"assistantMessageID": message_id}),
        ));
    }
    let mut tool_parts: Vec<Value> = Vec::new();
    for (ordinal, part) in content.iter().enumerate() {
        match part["type"].as_str() {
            Some("text") => {
                events.push((
                    "session.text.started".into(),
                    1,
                    json!({"assistantMessageID": message_id, "ordinal": ordinal}),
                ));
                events.push((
                    "session.text.ended".into(),
                    1,
                    json!({"assistantMessageID": message_id, "ordinal": ordinal, "text": part["text"].as_str().unwrap_or_default()}),
                ));
            }
            Some("reasoning") => {
                events.push((
                    "session.reasoning.started".into(),
                    1,
                    json!({"assistantMessageID": message_id, "ordinal": ordinal}),
                ));
                events.push((
                    "session.reasoning.ended".into(),
                    1,
                    json!({"assistantMessageID": message_id, "ordinal": ordinal, "text": part["text"].as_str().unwrap_or_default()}),
                ));
            }
            Some("tool") => tool_parts.push(part.clone()),
            _ => {}
        }
    }
    for part in &tool_parts {
        let call_id = part["id"].as_str().unwrap_or_default();
        let name = part["name"].as_str().unwrap_or_default();
        let input = &part["state"]["input"];
        events.push((
            "session.tool.input.started".into(),
            1,
            json!({"assistantMessageID": message_id, "id": call_id, "name": name}),
        ));
        events.push((
            "session.tool.input.ended".into(),
            1,
            json!({"assistantMessageID": message_id, "id": call_id, "text": serde_json::to_string(input).unwrap_or_default()}),
        ));
    }
    events.push((
        "session.step.streamed".into(),
        1,
        json!({"assistantMessageID": message_id}),
    ));
    for part in &tool_parts {
        let call_id = part["id"].as_str().unwrap_or_default();
        let state = &part["state"];
        let input = &state["input"];
        let input_value = if input.is_object() {
            input.clone()
        } else {
            json!({"value": input})
        };
        events.push((
            "session.tool.called".into(),
            1,
            json!({"assistantMessageID": message_id, "id": call_id, "input": input_value, "executed": false}),
        ));
        match state["status"].as_str() {
            Some("completed") => events.push((
                "session.tool.success".into(),
                2,
                json!({"assistantMessageID": message_id, "id": call_id, "content": [{"type": "text", "text": state["output"].as_str().unwrap_or_default()}], "executed": false}),
            )),
            Some("error") => events.push((
                "session.tool.failed".into(),
                2,
                json!({"assistantMessageID": message_id, "id": call_id, "error": {"type": "tool.execution", "message": state["error"].as_str().unwrap_or_default()}, "executed": false}),
            )),
            _ => {}
        }
    }
    let (finish, raw_finish) = canonical_finish_value(stop_reason);
    let (tokens_json, cost) = match &usage {
        Some((miss, visible, reasoning, cache_read, usage_cost)) => (
            json!({
                "input": miss,
                "output": visible,
                "reasoning": reasoning,
                "cache": {"read": cache_read, "write": 0},
            }),
            *usage_cost,
        ),
        None => {
            let tokens = message.get("tokens").cloned().unwrap_or_else(|| {
                json!({"input": 0, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0}})
            });
            let reasoning = tokens["reasoning"].as_u64().unwrap_or(0);
            let cache_read = tokens["cache"]["read"].as_u64().unwrap_or(0);
            let input_raw = tokens["input"].as_u64().unwrap_or(0);
            (
                json!({
                    "input": input_raw.saturating_sub(cache_read),
                    "output": tokens["output"]
                        .as_u64()
                        .unwrap_or(0)
                        .saturating_sub(reasoning),
                    "reasoning": reasoning,
                    "cache": {"read": cache_read, "write": tokens["cache"]["write"].as_u64().unwrap_or(0)},
                }),
                message["cost"].as_f64().unwrap_or(0.0),
            )
        }
    };
    if finish == json!("content-filter") {
        let mut failed = json!({
            "assistantMessageID": message_id,
            "finish": finish,
            "error": {"type": "provider.content-filter", "message": ""},
        });
        if let Some(raw) = raw_finish {
            failed["rawFinish"] = raw;
        }
        if usage.is_some() {
            failed["cost"] = json!(cost);
            failed["tokens"] = tokens_json;
        }
        events.push(("session.step.failed".into(), 1, failed));
        return events;
    }
    let mut ended = json!({
        "assistantMessageID": message_id,
        "finish": finish,
        "cost": cost,
        "tokens": tokens_json,
    });
    if let Some(raw) = raw_finish {
        ended["rawFinish"] = raw;
    }
    events.push(("session.step.ended".into(), 1, ended));
    events
}

/// Maps one rollout line to canonical durable events
/// (type, durable version, data without sessionID).
#[allow(clippy::too_many_arguments)]
fn canonical_line_events(
    line: &stark_store::rollout::RolloutLine,
    ordinal: u64,
    projected: &std::collections::HashMap<String, Value>,
    call_to_message: &std::collections::HashMap<String, String>,
    message_line_ids: &std::collections::HashSet<String>,
    session_title: Option<&str>,
    state: &mut CanonicalLogState,
) -> Vec<(String, u32, Value)> {
    use stark_store::rollout::{EventMsgPayload, ResponseItemPayload, RolloutItem};
    let reuse_rollout_event =
        |line: &stark_store::rollout::RolloutLine| -> Vec<(String, u32, Value)> {
            let (event_type, data) = rollout_event(line);
            let version = if event_type == "session.instructions.updated" {
                2
            } else {
                1
            };
            let data = serde_json::from_str(&data).unwrap_or(Value::String(data));
            vec![(event_type.to_string(), version, data)]
        };
    match &line.item {
        RolloutItem::SessionMeta { payload } => {
            let mut data = json!({
                "projectID": payload.workspace_id,
                "location": {"directory": payload.cwd},
                "slug": payload.session_id,
                "version": "v2",
            });
            if let Some(title) = session_title.filter(|title| !title.is_empty()) {
                data["title"] = json!(title);
            }
            if let (Some(model), Some(provider)) = (&payload.model, &payload.provider)
                && let Some(reference) = session_model_ref(&format!("{provider}/{model}"), provider)
            {
                data["model"] = reference;
            }
            vec![("session.created".into(), 1, data)]
        }
        RolloutItem::EventMsg { payload } => match payload {
            EventMsgPayload::TurnStarted { .. } => {
                vec![("session.execution.started".into(), 1, json!({}))]
            }
            EventMsgPayload::AgentContext { agent_key, .. } => {
                state.current_agent = Some(agent_key.clone());
                Vec::new()
            }
            EventMsgPayload::Idle { outcome, error } => {
                use stark_store::rollout::IdleOutcome;
                match outcome {
                    IdleOutcome::Succeeded => {
                        vec![("session.execution.succeeded".into(), 1, json!({}))]
                    }
                    IdleOutcome::Failed => vec![(
                        "session.execution.failed".into(),
                        1,
                        json!({"error": error.as_ref().map_or_else(
                            || json!({"type": "unknown", "message": ""}),
                            |value| stark_store::rollout::session_error_value(value),
                        )}),
                    )],
                    IdleOutcome::Interrupted => vec![(
                        "session.execution.interrupted".into(),
                        1,
                        json!({"reason": "user"}),
                    )],
                }
            }
            EventMsgPayload::AgentSwitched { agent, previous } => {
                state.current_agent = Some(agent.clone());
                let mut data = json!({"agent": agent});
                if let Some(previous) = previous {
                    data["previous"] = json!(previous);
                }
                vec![("session.agent.selected".into(), 1, data)]
            }
            EventMsgPayload::ModelSwitched { model, previous } => {
                let (model_ref, previous_ref) = canonical_model_ref(model, previous);
                state.last_model = Some(model_ref.clone());
                let mut data = json!({"model": model_ref});
                if let Some(previous) = previous_ref {
                    data["previous"] = previous;
                }
                vec![("session.model.selected".into(), 1, data)]
            }
            EventMsgPayload::TurnComplete { .. }
            | EventMsgPayload::TurnAborted { .. }
            | EventMsgPayload::Error { .. }
            | EventMsgPayload::Warning { .. } => Vec::new(),
            _ => reuse_rollout_event(line),
        },
        RolloutItem::ResponseItem {
            payload:
                ResponseItemPayload::Message {
                    id: payload_id,
                    role,
                    provider,
                    model,
                    stop_reason,
                    ..
                },
            ..
        } => {
            if role == "assistant" {
                if let (Some(provider), Some(model)) = (provider, model)
                    && let Some(reference) =
                        session_model_ref(&format!("{provider}/{model}"), provider)
                {
                    state.last_model = Some(reference);
                }
                let key = payload_id.clone().unwrap_or_else(|| format!("m{ordinal}"));
                if state.emitted_steps.insert(key.clone())
                    && let Some(message) = projected.get(&key)
                {
                    let prefix = std::mem::take(&mut state.pending_reasoning);
                    let usage = state.usage_queue.pop_front();
                    let agent = state.current_agent.clone();
                    return canonical_step_for_message(
                        message,
                        stop_reason.as_deref(),
                        agent.as_deref(),
                        state.last_model.as_ref(),
                        prefix,
                        usage,
                    );
                }
                Vec::new()
            } else if role == "system" {
                reuse_rollout_event(line)
            } else {
                Vec::new()
            }
        }
        RolloutItem::ResponseItem {
            payload: ResponseItemPayload::FunctionCall { call_id, .. },
            ..
        } => {
            if let Some(key) = call_to_message.get(call_id.as_str())
                && !message_line_ids.contains(key)
                && state.emitted_steps.insert(key.clone())
                && let Some(message) = projected.get(key)
            {
                let prefix = std::mem::take(&mut state.pending_reasoning);
                let usage = state.usage_queue.pop_front();
                let agent = state.current_agent.clone();
                return canonical_step_for_message(
                    message,
                    None,
                    agent.as_deref(),
                    state.last_model.as_ref(),
                    prefix,
                    usage,
                );
            }
            Vec::new()
        }
        RolloutItem::ResponseItem {
            payload: ResponseItemPayload::Reasoning { summary, .. },
            ..
        } => {
            let text: String = summary.iter().map(|entry| entry.text.as_str()).collect();
            if !text.is_empty() {
                state
                    .pending_reasoning
                    .push(json!({"type": "reasoning", "text": text}));
            }
            Vec::new()
        }
        RolloutItem::TokenUsageRecord { payload } => {
            let cached = payload.cached_tokens.unwrap_or(0).min(payload.input_tokens);
            let reasoning = payload.reasoning_tokens.unwrap_or(0);
            let tuple = (
                payload.input_tokens - cached,
                payload.output_tokens.saturating_sub(reasoning),
                reasoning,
                cached,
                payload.cost.unwrap_or(0.0),
            );
            match payload.source.as_deref() {
                Some(source @ ("generate" | "title" | "compaction")) => {
                    vec![(
                        "session.usage.recorded".into(),
                        1,
                        json!({
                            "source": source,
                            "cost": tuple.4,
                            "tokens": {
                                "input": tuple.0,
                                "output": tuple.1,
                                "reasoning": tuple.2,
                                "cache": {"read": tuple.3, "write": 0},
                            },
                        }),
                    )]
                }
                _ => {
                    if state.in_compaction {
                        state.compaction_usage = Some(tuple);
                    } else {
                        state.usage_queue.push_back(tuple);
                    }
                    Vec::new()
                }
            }
        }
        RolloutItem::Compacted { payload } => {
            let mut events: Vec<(String, u32, Value)> = Vec::new();
            match payload.status.as_str() {
                "running" => {
                    state.in_compaction = true;
                    state.compaction_usage = None;
                }
                "completed" | "failed" => {
                    if let Some((miss, visible, reasoning, cache_read, cost)) =
                        state.compaction_usage.take()
                    {
                        events.push((
                            "session.usage.recorded".into(),
                            1,
                            json!({
                                "source": "compaction",
                                "cost": cost,
                                "tokens": {
                                    "input": miss,
                                    "output": visible,
                                    "reasoning": reasoning,
                                    "cache": {"read": cache_read, "write": 0},
                                },
                            }),
                        ));
                    }
                    state.in_compaction = false;
                }
                _ => {}
            }
            events.extend(reuse_rollout_event(line));
            events
        }
        _ => Vec::new(),
    }
}

/// Canonical durable replay values + max mapped seq over all lines
/// (upstream `bus.log` + durable filter, read-side remapped).
/// `session.step.ended` is held pending so a following error line
/// can settle the step as `session.step.failed` instead.
fn canonical_log_values(
    chat_id: &str,
    cursor: &mut Option<u64>,
    lines: &[stark_store::rollout::RolloutLine],
    types: &Option<Arc<HashSet<String>>>,
    session_title: Option<&str>,
) -> (Vec<Value>, Option<u64>) {
    use stark_store::rollout::{EventMsgPayload, ResponseItemPayload, RolloutItem};
    let projected_messages = map_rollout_messages_from_lines(lines, chat_id);
    let mut projected: std::collections::HashMap<String, Value> = Default::default();
    let mut call_to_message: std::collections::HashMap<String, String> = Default::default();
    for message in &projected_messages {
        let Some(id) = message["id"].as_str() else {
            continue;
        };
        if let Some(content) = message["content"].as_array() {
            for part in content {
                if part["type"] == "tool"
                    && let Some(call_id) = part["id"].as_str()
                {
                    call_to_message.insert(call_id.to_string(), id.to_string());
                }
            }
        }
        projected.insert(id.to_string(), message.clone());
    }
    let mut message_line_ids: std::collections::HashSet<String> = Default::default();
    for (index, line) in lines.iter().enumerate() {
        if let RolloutItem::ResponseItem {
            payload: ResponseItemPayload::Message { id, role, .. },
            ..
        } = &line.item
            && role == "assistant"
        {
            let ordinal = line.ordinal.unwrap_or(index as u64 + 1);
            message_line_ids.insert(id.clone().unwrap_or_else(|| format!("m{ordinal}")));
        }
    }
    let mut state = CanonicalLogState::default();
    let mut max_seq: Option<u64> = None;
    let mut values: Vec<Value> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let ordinal = line.ordinal.unwrap_or(index as u64 + 1);
        let created = line_created(line);
        let error_message: Option<String> = match &line.item {
            RolloutItem::EventMsg {
                payload: EventMsgPayload::Error { message, .. },
            } => Some(message.clone()),
            RolloutItem::EventMsg {
                payload: EventMsgPayload::TurnAborted { reason, .. },
            } => Some(if reason.is_empty() {
                "aborted".to_string()
            } else {
                reason.clone()
            }),
            _ => None,
        };
        if error_message.is_some() {
            if let Some((seq, pending_created, _, _, mut ended_data)) = state.pending_ended.take() {
                let error_type = if matches!(
                    &line.item,
                    RolloutItem::EventMsg {
                        payload: EventMsgPayload::TurnAborted { .. },
                        ..
                    }
                ) {
                    "aborted"
                } else {
                    "unknown"
                };
                ended_data["error"] = json!({
                    "type": error_type,
                    "message": error_message.clone().unwrap_or_default(),
                });
                *cursor = Some(cursor.map_or(seq, |current| current.max(seq)));
                if types
                    .as_ref()
                    .is_none_or(|allowed| allowed.contains("session.step.failed"))
                {
                    values.push(canonical_event_value(
                        chat_id,
                        seq,
                        pending_created,
                        "session.step.failed",
                        1,
                        ended_data,
                    ));
                }
                let _ = created;
            }
            continue;
        }
        let events = canonical_line_events(
            line,
            ordinal,
            &projected,
            &call_to_message,
            &message_line_ids,
            session_title,
            &mut state,
        );
        for (sub, (event_type, version, data)) in events.into_iter().enumerate() {
            let seq = ordinal * 1_000_000 + sub as u64;
            max_seq = Some(max_seq.map_or(seq, |current| current.max(seq)));
            if event_type == "session.step.started"
                && let Some((pseq, pcreated, ptype, pversion, pdata)) = state.pending_ended.take()
            {
                *cursor = Some(cursor.map_or(pseq, |current| current.max(pseq)));
                if types
                    .as_ref()
                    .is_none_or(|allowed| allowed.contains(&ptype))
                {
                    values.push(canonical_event_value(
                        chat_id, pseq, pcreated, &ptype, pversion, pdata,
                    ));
                }
            }
            if event_type == "session.step.ended" {
                state.pending_ended = Some((seq, created, event_type, version, data));
                continue;
            }
            if cursor.is_some_and(|current| seq <= current) {
                continue;
            }
            *cursor = Some(cursor.map_or(seq, |current| current.max(seq)));
            if let Some(types) = types
                && !types.contains(&event_type)
            {
                continue;
            }
            values.push(canonical_event_value(
                chat_id,
                seq,
                created,
                &event_type,
                version,
                data,
            ));
        }
    }
    if let Some((pseq, pcreated, ptype, pversion, pdata)) = state.pending_ended.take() {
        *cursor = Some(cursor.map_or(pseq, |current| current.max(pseq)));
        if types
            .as_ref()
            .is_none_or(|allowed| allowed.contains(&ptype))
        {
            values.push(canonical_event_value(
                chat_id, pseq, pcreated, &ptype, pversion, pdata,
            ));
        }
    }
    (values, max_seq)
}

fn line_created(line: &stark_store::rollout::RolloutLine) -> i64 {
    chrono::DateTime::parse_from_rfc3339(&line.timestamp)
        .map(|date| date.timestamp_millis())
        .unwrap_or_else(|_| Utc::now().timestamp_millis())
}

fn log_synced_value(chat_id: &str, seq: Option<u64>) -> Value {
    let mut value = json!({
        "type": "log.synced",
        "aggregateID": chat_id,
    });
    if let Some(seq) = seq {
        value["seq"] = json!(seq);
    }
    value
}

#[derive(Debug, Deserialize)]
struct ChatRequest {
    chat_id: String,
}

async fn abort_handler(
    State(state): State<ServerState>,
    Json(request): Json<ChatRequest>,
) -> Json<Value> {
    // Stop-tree propagation, following `vendor/opencode` `stop-tree.ts`:
    // mark/cancel the session's own background work first, cancel pending
    // inbox, interrupt the session, then recurse into children until
    // quiescent. Stark-owned multi-level agents are the tree; jobs/chat
    // parents encode it. The stopping marks live in-process (like
    // `CodeModeAgents.markStopping`): late settlements check them.
    // DIVERGES FROM vendor/opencode
    // (packages/core/src/session/stop-tree.ts): recursion carries an
    // ancestor cycle guard for corrupt parent links, and the settle
    // wait polls active-run flags instead of `sessions.wait`.
    let root = request.chat_id.clone();
    let ok = stop_tree(&state, &root).await;
    Json(json!({"ok": ok}))
}

/// Depth-first stop of a session subtree. Returns true when anything was
/// stopped (run cancelled, child cancelled, agent cancelled, or inbox row
/// cancelled). Loop-bounded by tree size; children created mid-stop are
/// caught by the quiescence re-check, like upstream's `while (true)`.
async fn stop_tree(state: &ServerState, root: &str) -> bool {
    // Concurrency guard: a second stop of the same tree joins the first
    // instead of racing cancels. Process-local, Session-ID keyed.
    static STOPPING: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let stopping = STOPPING.get_or_init(|| Mutex::new(HashSet::new()));
    {
        let mut set = stopping.lock().unwrap();
        if !set.insert(root.to_string()) {
            return false;
        }
    }
    let result = stop_tree_inner(state, root, &mut HashSet::new()).await;
    stopping.lock().unwrap().remove(root);
    result
}

async fn stop_tree_inner(state: &ServerState, root: &str, ancestors: &mut HashSet<String>) -> bool {
    // Cycle guard for corrupt parent links (upstream assumes a tree and
    // recurses unbounded; Stark recurses the same way, with the
    // ancestor set only breaking data cycles).
    if !ancestors.insert(root.to_string()) {
        return false;
    }
    // Upstream order (stop-tree.ts): mark stopping FIRST (root and
    // children before any cancel, so no late settlement reports to a
    // parent), then per pass: cancel pending inbox, cancel session
    // jobs, interrupt, wait for settle, cancel jobs again, recurse
    // into children; repeat until quiescent.
    mark_stopping(root);
    let mut stopped_any = false;
    let mut stopped_children: HashSet<String> = HashSet::new();
    loop {
        if let Ok(inputs) = state.store.list_inputs(root).await {
            for input in &inputs {
                if state.store.cancel_input(&input.id).await.unwrap_or(false) {
                    stopped_any = true;
                }
            }
        }
        let known_children = child_chat_ids(state, root).await;
        for child in &known_children {
            mark_stopping(child);
        }
        if cancel_session_jobs(state, root).await {
            stopped_any = true;
        }
        if state.runs.cancel(root) {
            stopped_any = true;
        }
        if stark_core::cancel_child_run(root) {
            stopped_any = true;
        }
        if stark_core::cancel_agent_run(root) {
            stopped_any = true;
        }
        // Upstream `sessions.wait`: poll until the execution settles
        // (no arbitrary bound; cancel tokens fire at phase boundaries).
        while state.runs.is_running(root) || stark_core::child_run_active(root) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if cancel_session_jobs(state, root).await {
            stopped_any = true;
        }
        for child in child_chat_ids(state, root).await {
            stopped_children.insert(child.clone());
            if Box::pin(stop_tree_inner(state, &child, ancestors)).await {
                stopped_any = true;
            }
        }
        for child in &known_children {
            unmark_stopping(child);
        }
        let remaining = state
            .store
            .list_inputs(root)
            .await
            .map(|rows| rows.len())
            .unwrap_or(0);
        let still_active = state.runs.is_running(root) || stark_core::child_run_active(root);
        let has_new_child = child_chat_ids(state, root)
            .await
            .into_iter()
            .any(|child| !stopped_children.contains(&child));
        if remaining == 0 && !still_active && !has_new_child {
            break;
        }
    }
    ancestors.remove(root);
    unmark_stopping(root);
    stopped_any
}

/// Cancels the session's running background jobs (upstream
/// `jobs.cancelSession(sessionID, { quiet: true })`): generic-registry
/// shell/codemode/subagent/image/video rows plus legacy durable
/// JobStore rows (parent chat -> child chat runs). Returns whether
/// anything was cancelled.
async fn cancel_session_jobs(state: &ServerState, session_id: &str) -> bool {
    use stark_tools::job_registry::{JobFilter, JobKind, JobRegistry, JobStatus};
    let mut cancelled = false;
    if let Ok(jobs) = state.store.jobs().list(session_id, Some("running")).await {
        for job in &jobs {
            if job.chat_id.trim().is_empty() {
                continue;
            }
            mark_stopping(job.chat_id.as_str());
            if stark_core::cancel_child_run(&job.chat_id)
                || stark_core::cancel_agent_run(&job.chat_id)
            {
                cancelled = true;
            }
        }
    }
    let registry = JobRegistry::for_root(state.harness_root.clone());
    let running = registry.list(
        &JobFilter {
            session_id: Some(session_id.to_string()),
            status: Some(JobStatus::Running),
            ..Default::default()
        },
        &|_| None,
    );
    for info in running {
        match info.kind {
            JobKind::Shell => {
                let shell_id = info.shell_id.clone().unwrap_or_else(|| info.id.clone());
                let _ = state.shells.stop(&shell_id, "killed").await;
                registry.update(&info.id, JobStatus::Cancelled, None, None);
                cancelled = true;
            }
            JobKind::Codemode => {
                let manager =
                    stark_tools::WorkerManager::for_chat(&state.harness_root, &info.session_id);
                if !manager.cancel(&info.id).await {
                    registry.update(&info.id, JobStatus::Cancelled, None, None);
                }
                cancelled = true;
            }
            JobKind::Subagent => {
                if let Some(child) = info.child_session_id.as_deref()
                    && let Ok(store) = AgentStore::open(&state.harness_root).await
                    && let Ok(Some(agent)) = store.by_chat(child).await
                {
                    stark_core::cancel_agent_run(&agent.id);
                    let _ = store.set_status(&agent.id, "cancelled", false).await;
                }
                registry.update(&info.id, JobStatus::Cancelled, None, None);
                cancelled = true;
            }
            JobKind::Image | JobKind::Video => {
                registry.update(&info.id, JobStatus::Cancelled, None, None);
                cancelled = true;
            }
        }
    }
    cancelled
}

/// Child session ids of `parent`: chats with `parent_chat_id == parent`
/// (store rows) plus job children (`jobs.parent_chat_id == parent`).
async fn child_chat_ids(state: &ServerState, parent: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Ok(jobs) = state.store.jobs().list(parent, None).await {
        for job in &jobs {
            if !job.chat_id.trim().is_empty() {
                out.push(job.chat_id.clone());
            }
        }
    }
    // Store chats across every workspace, filtered by parent.
    for chat in &state.store.all_chats().await {
        let parent_of = chat
            .get("parentChatId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let id = chat.get("id").and_then(Value::as_str).unwrap_or("").trim();
        if parent_of == parent && !id.is_empty() && id != parent {
            out.push(id.to_string());
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Process-local stopping marks, mirroring `CodeModeAgents.markStopping`.
/// Settlement paths that would report a finished child to its parent check
/// this set upstream (`subagent-report.ts:92-99`); Stark's job-done hook
/// consults it so a stop never wakes a parent with a synthetic result.
fn stopping_marks() -> &'static Mutex<HashSet<String>> {
    static MARKS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    MARKS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn mark_stopping(session_id: &str) {
    if !session_id.trim().is_empty() {
        stopping_marks()
            .lock()
            .unwrap()
            .insert(session_id.to_string());
    }
}

fn unmark_stopping(session_id: &str) {
    stopping_marks().lock().unwrap().remove(session_id);
}

pub(crate) fn is_stopping(session_id: &str) -> bool {
    stopping_marks().lock().unwrap().contains(session_id)
}

async fn health_handler(State(state): State<ServerState>) -> Json<Value> {
    let audit = state
        .store
        .audit_counts()
        .await
        .unwrap_or_else(|_| json!({}));
    Json(json!({
        "ok": true,
        "code_version": "stark-rs-0.1",
        // Set by stark-launcher for the bundled desktop server; empty on the
        // VPS, where `build` names the deployed commit instead.
        "app_version": std::env::var("STARK_APP_VERSION").unwrap_or_default(),
        "build": std::env::var("STARK_BUILD_SHA").unwrap_or_default(),
        "origin": server_origin(),
        "cap": state.runs.limit(),
        "code_mode": stark_tools::code_mode_runtime_status(&state.harness_root),
        "audit": audit,
    }))
}

#[derive(Debug, Deserialize)]
struct AuditQuery {
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    chat_id: Option<String>,
    #[serde(default)]
    since: Option<String>,
}

async fn audit_handler(
    State(state): State<ServerState>,
    Query(query): Query<AuditQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let events = state
        .store
        .list_audit(
            query.limit.unwrap_or(200),
            query
                .kind
                .as_deref()
                .map(str::trim)
                .filter(|kind| !kind.is_empty()),
            query
                .chat_id
                .as_deref()
                .map(str::trim)
                .filter(|chat| !chat.is_empty()),
            query
                .since
                .as_deref()
                .map(str::trim)
                .filter(|since| !since.is_empty()),
        )
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error.to_string()})),
            )
        })?;
    Ok(Json(json!({"events": events})))
}

/// Which machine this server is: "local" by default, "vps" when
/// `STARK_ORIGIN=vps` is set on the cloud box. Rune's cloud badge reads this;
/// no absolute paths ever leave the server.
fn server_origin() -> String {
    std::env::var("STARK_ORIGIN")
        .ok()
        .map(|value| value.trim().to_lowercase())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "local".to_string())
}

#[derive(Debug, Deserialize)]
struct StateQuery {
    chat_id: Option<String>,
}

async fn state_handler(
    State(state): State<ServerState>,
    Query(query): Query<StateQuery>,
) -> Json<Value> {
    let mut value = state
        .runs
        .state(query.chat_id.as_deref())
        .or_else(|| {
            query
                .chat_id
                .as_deref()
                .and_then(stark_core::child_run_state)
                .and_then(|state| serde_json::to_value(state).ok())
        })
        .unwrap_or_else(|| serde_json::to_value(AppState::default()).unwrap_or(Value::Null));
    hydrate_plan(&state.harness_root, &mut value, query.chat_id.as_deref()).await;
    Json(value)
}

async fn hydrate_plan(harness_root: &std::path::Path, value: &mut Value, chat_id: Option<&str>) {
    // Stateless todowrite (upstream): the plan is the latest recorded
    // todowrite call in the chat rollout, keyed "todo".
    let Some(chat_id) = chat_id.filter(|chat_id| !chat_id.is_empty()) else {
        return;
    };
    let Some(path) = stark_store::rollout::find_rollout(harness_root, chat_id) else {
        return;
    };
    let lines = stark_store::rollout::read_rollout(&path);
    let Some(todos) = stark_store::rollout::latest_todowrite(&lines) else {
        return;
    };
    let items: Vec<stark_contract::PlanItem> = todos
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(stark_contract::PlanItem {
                        step: item.get("content")?.as_str()?.to_string(),
                        status: item
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("pending")
                            .to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    if !items.is_empty() {
        value["plan"] = serde_json::to_value(std::collections::BTreeMap::from([(
            "todo".to_string(),
            items,
        )]))
        .unwrap_or(Value::Null);
    }
}

#[derive(Debug, Deserialize)]
struct HistoryQuery {
    limit: Option<usize>,
}

async fn history_handler(
    State(state): State<ServerState>,
    Query(query): Query<HistoryQuery>,
) -> Json<Value> {
    let prompts = state
        .store
        .recent_user_prompts(query.limit.unwrap_or(20))
        .await
        .unwrap_or_default();
    Json(json!({"prompts": prompts}))
}

#[derive(Debug, Deserialize)]
struct ActiveQuery {
    chat_id: Option<String>,
    workspace_path: Option<String>,
}

async fn active_handler(
    State(state): State<ServerState>,
    Query(query): Query<ActiveQuery>,
) -> Json<Value> {
    let _ = query.workspace_path;
    let mut active = state.runs.active(query.chat_id.as_deref());
    if !active["running"].as_bool().unwrap_or(false)
        && let Some(chat_id) = query.chat_id.as_deref()
        && let Some(started_at) = stark_core::child_run_started_at(chat_id)
    {
        active = json!({
            "running": true,
            "workspace_path": "",
            "chat_id": chat_id,
            "started_at": started_at,
        });
    }
    // Cloud badge data: every running chat (drives per-row dots + the
    // details drawer), plus the host origin and concurrency cap. The
    // legacy per-chat fields above stay byte-identical.
    if let Ok(mut map) = serde_json::from_value::<serde_json::Map<String, Value>>(active.clone()) {
        map.insert("runs".to_string(), json!(state.runs.list_active()));
        map.insert("cap".to_string(), json!(state.runs.limit()));
        map.insert("origin".to_string(), json!(server_origin()));
        return Json(Value::Object(map));
    }
    Json(active)
}

/// Cloud handoff status: which machine this is, whether a VPS target is
/// configured (host only, never the token), the concurrency cap, and the
/// currently running chats. Powers the Cloud runs view and the per-chat
/// cloud badge.
#[derive(Debug, Deserialize, Default)]
struct CloudStatusQuery {
    #[serde(default)]
    local: Option<String>,
}

async fn cloud_status_handler(
    State(state): State<ServerState>,
    Query(query): Query<CloudStatusQuery>,
) -> Json<Value> {
    let config = cloud::config_report(&state.harness_root);
    let mut value = json!({
        "origin": server_origin(),
        "cap": state.runs.limit(),
        "build": std::env::var("STARK_BUILD_SHA").unwrap_or_default(),
        "app_version": std::env::var("STARK_APP_VERSION").unwrap_or_default(),
        "runs": state.runs.list_active(),
        "config": config,
        "configured": config["configured"],
        "cloud_host": config["cloud_host"],
        "has_token": config["has_token"],
        "source": config["source"],
        "url": config["url"],
    });
    if !query_flag(query.local.as_deref()) {
        value["remote"] = cloud::remote_status(&state.harness_root).await;
    }
    Json(value)
}

async fn cloud_config_handler(State(state): State<ServerState>) -> Json<Value> {
    Json(json!({ "config": cloud::config_report(&state.harness_root) }))
}

#[derive(Debug, Deserialize)]
struct CloudConfigRequest {
    #[serde(default)]
    url: String,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    clear_token: bool,
}

async fn cloud_config_save_handler(
    State(state): State<ServerState>,
    Json(request): Json<CloudConfigRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    cloud::save_config(
        &state.harness_root,
        &request.url,
        request.token.as_deref(),
        request.clear_token,
    )
    .map(|config| Json(json!({ "config": config })))
    .map_err(bad_request)
}

async fn cloud_test_handler(
    State(state): State<ServerState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    cloud::test_target(&state.harness_root)
        .await
        .map(|health| Json(json!({ "health": health })))
        .map_err(bad_request)
}

async fn cloud_connect_handler(
    State(state): State<ServerState>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !address.ip().is_loopback() {
        return Err((StatusCode::FORBIDDEN, Json(json!({"error": "Local only"}))));
    }
    cloud::connect_info(&state.harness_root)
        .map(|target| Json(json!({ "target": target })))
        .map_err(bad_request)
}

#[derive(Debug, Deserialize, Default)]
struct CloudHandoffsQuery {
    #[serde(default)]
    sync: Option<String>,
    #[serde(default)]
    live: Option<String>,
}

async fn cloud_handoffs_handler(
    State(state): State<ServerState>,
    Query(query): Query<CloudHandoffsQuery>,
) -> Json<Value> {
    let (handoffs, sync_error) = if query_flag(query.sync.as_deref()) {
        cloud::sync_handoffs(&state.harness_root).await
    } else {
        (cloud::load_handoffs(&state.harness_root), None)
    };
    if query_flag(query.live.as_deref()) {
        let mut values = Vec::with_capacity(handoffs.len());
        for handoff in handoffs {
            values.push(cloud_handoff_view(&state, handoff).await);
        }
        return Json(json!({ "handoffs": values, "sync_error": sync_error }));
    }
    Json(json!({ "handoffs": handoffs, "sync_error": sync_error }))
}

async fn cloud_handoff_handler(
    State(state): State<ServerState>,
    Path(handoff_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let handoff = cloud::load_handoffs(&state.harness_root)
        .into_iter()
        .find(|item| item.id == handoff_id)
        .ok_or_else(|| not_found(format!("unknown handoff '{handoff_id}'")))?;
    Ok(Json(json!({ "handoff": handoff })))
}

/// Extra live fields for a handoff stored on a receiver. Local handoff records
/// keep the values synced by `sync_handoffs`; the receiver derives them from
/// its own run/group state on every read.
async fn cloud_handoff_view(state: &ServerState, handoff: cloud::CloudHandoff) -> Value {
    let mut value = serde_json::to_value(&handoff).unwrap_or_else(|_| json!({}));
    let (run_state, running) = match handoff.kind.as_str() {
        "chat" | "workspace" => {
            let running = handoff
                .chat_id
                .as_deref()
                .is_some_and(|id| state.runs.is_running(id) || stark_core::child_run_active(id));
            let run_error = handoff
                .run_error
                .as_deref()
                .is_some_and(|error| !error.trim().is_empty());
            let state = if running {
                "running"
            } else if run_error {
                "failed"
            } else if handoff.run_id.is_some() {
                "finished"
            } else {
                "imported"
            };
            (state, running)
        }
        "group" => {
            let mut status = "imported";
            let mut running = false;
            if let Some(group_id) = handoff.group_id.as_deref()
                && let Ok(detail) = state.groups.detail(group_id, 1).await
            {
                let project = detail.get("project").unwrap_or(&detail);
                let value = project.get("status").and_then(Value::as_str).unwrap_or("");
                (status, running) = match value {
                    "running" | "planning" => ("running", true),
                    "paused" => ("paused", false),
                    "done" => ("done", false),
                    "failed" => ("failed", false),
                    _ => ("imported", false),
                };
            }
            (status, running)
        }
        _ => ("imported", false),
    };
    value["remote_state"] = json!(run_state);
    value["remote_run"] = json!(running);
    value["remote_checked_at"] = json!(cloud::now_iso());
    value
}

async fn cloud_export_handler(
    State(state): State<ServerState>,
    Path(handoff_id): Path<String>,
) -> Result<Response, (StatusCode, Json<Value>)> {
    let handoff = cloud::load_handoffs(&state.harness_root)
        .into_iter()
        .find(|item| item.id == handoff_id)
        .ok_or_else(|| not_found(format!("unknown handoff '{handoff_id}'")))?;
    if let Some(chat_id) = handoff.chat_id.as_deref()
        && (state.runs.is_running(chat_id) || stark_core::child_run_active(chat_id))
    {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "Stop the cloud run before bringing the work back."})),
        ));
    }
    if let Some(group_id) = handoff.group_id.as_deref()
        && let Ok(detail) = state.groups.detail(group_id, 1).await
    {
        let status = detail
            .get("project")
            .and_then(|project| project.get("status"))
            .and_then(Value::as_str)
            .or_else(|| detail.get("status").and_then(Value::as_str))
            .unwrap_or("");
        if matches!(status, "running" | "planning") {
            return Err((
                StatusCode::CONFLICT,
                Json(json!({"error": "Stop the cloud board before bringing it back."})),
            ));
        }
    }
    let bytes = cloud::export_handoff(
        &state.harness_root,
        &state.store,
        &state.groups,
        &handoff_id,
    )
    .await
    .map_err(bad_request)?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/zip")
        .body(Body::from(bytes))
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error.to_string()})),
            )
        })
}

#[derive(Debug, Deserialize, Default)]
struct CloudPullRequest {
    #[serde(default)]
    replace: Option<bool>,
}

async fn cloud_apply_handler(
    State(state): State<ServerState>,
    Path(handoff_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    cloud::apply_handoff_return(&state.harness_root, &handoff_id)
        .map(Json)
        .map_err(bad_request)
}

async fn cloud_stop_handler(
    State(state): State<ServerState>,
    Path(handoff_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    cloud::stop_handoff(&state.harness_root, &handoff_id)
        .await
        .map(|handoff| Json(json!({ "handoff": handoff })))
        .map_err(bad_request)
}

async fn cloud_pull_handler(
    State(state): State<ServerState>,
    Path(handoff_id): Path<String>,
    Json(request): Json<CloudPullRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    cloud::pull_handoff(
        &state.harness_root,
        &state.store,
        &state.groups,
        &handoff_id,
        request.replace.unwrap_or(false),
    )
    .await
    .map(Json)
    .map_err(bad_request)
}

async fn cloud_retry_handler(
    State(state): State<ServerState>,
    Path(handoff_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    cloud::retry_handoff(&state.harness_root, &handoff_id)
        .await
        .map(|handoff| Json(json!({ "handoff": handoff })))
        .map_err(bad_request)
}

#[derive(Debug, Deserialize)]
struct CloudSendRequest {
    #[serde(default)]
    chat_id: Option<String>,
    #[serde(default)]
    workspace_id: String,
    #[serde(default)]
    group_id: Option<String>,
    #[serde(default)]
    task: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    start: Option<bool>,
}

async fn cloud_send_handler(
    State(state): State<ServerState>,
    Json(request): Json<CloudSendRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if request.workspace_id.trim().is_empty()
        && request
            .group_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .is_none()
    {
        return Err(bad_request("workspace_id is required".to_string()));
    }
    let chat_id = request
        .chat_id
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty());
    let group_id = request
        .group_id
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty());
    if group_id.is_none()
        && let Some(chat_id) = chat_id.as_deref()
        && (state.runs.is_running(chat_id) || stark_core::child_run_active(chat_id))
    {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "Stop the chat before sending it to the cloud."})),
        ));
    }
    if group_id.is_none() && chat_id.is_none() && !request.workspace_id.trim().is_empty() {
        for chat in state.store.list_chats(request.workspace_id.trim()).await {
            if let Some(id) = chat.get("id").and_then(Value::as_str)
                && (state.runs.is_running(id) || stark_core::child_run_active(id))
            {
                return Err((
                    StatusCode::CONFLICT,
                    Json(
                        json!({"error": "A chat in this workspace is still running. Stop it before sending the workspace."}),
                    ),
                ));
            }
        }
    }
    let send = cloud::SendRequest {
        chat_id,
        workspace_id: request.workspace_id.trim().to_string(),
        group_id,
        task: request
            .task
            .map(|task| task.trim().to_string())
            .filter(|task| !task.is_empty()),
        branch: request
            .branch
            .map(|branch| branch.trim().to_string())
            .filter(|branch| !branch.is_empty()),
        start: request.start,
    };
    match cloud::begin_handoff(&state.harness_root, &state.store, &state.groups, send).await {
        Ok(handoff) => Ok(Json(json!({ "handoff": handoff }))),
        Err(error) => Err(bad_request(error)),
    }
}

#[derive(Debug, Deserialize, Default)]
struct CloudReceiveQuery {
    #[serde(default)]
    force: Option<String>,
}

async fn cloud_receive_handler(
    State(state): State<ServerState>,
    Query(query): Query<CloudReceiveQuery>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let result = cloud::receive_package(
        &state.harness_root,
        &state.store,
        &state.groups,
        &body,
        query_flag(query.force.as_deref()),
    )
    .await
    .map_err(bad_request)?;
    let mut handoff = result.handoff.clone();
    if handoff.kind == "group"
        && let Some(task) = result
            .task
            .as_deref()
            .map(str::trim)
            .filter(|task| !task.is_empty())
        && let Some(group_id) = handoff.group_id.as_deref()
    {
        let _ = state
            .groups
            .update(
                group_id,
                "message",
                &json!({"body": task, "to": "all", "kind": "note"}),
            )
            .await;
    }
    if handoff.kind != "group"
        && result.start
        && handoff.run_id.is_none()
        && let Some(task) = result
            .task
            .as_deref()
            .map(str::trim)
            .filter(|task| !task.is_empty())
    {
        let chat_id = match handoff.chat_id.clone() {
            Some(chat_id) => Some(chat_id),
            None => {
                // A whole-workspace handoff with a task gets a fresh cloud chat
                // in that workspace, so the task is not silently dropped.
                let path = state
                    .registry
                    .get(&handoff.workspace_id)
                    .map(|record| record.path)
                    .unwrap_or_default();
                let title: String = task.chars().take(60).collect();
                match state
                    .store
                    .create_chat(&handoff.workspace_id, &path, &title, "")
                    .await
                {
                    Ok(chat) => {
                        let chat_id = chat
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if chat_id.is_empty() {
                            None
                        } else {
                            handoff =
                                cloud::set_handoff_chat(&state.harness_root, &handoff.id, &chat_id)
                                    .unwrap_or(handoff);
                            Some(chat_id)
                        }
                    }
                    Err(error) => {
                        let message = format!("Could not create the cloud chat: {error}");
                        handoff = cloud::set_handoff_run(
                            &state.harness_root,
                            &handoff.id,
                            None,
                            Some(message.clone()),
                            Some(message),
                        )
                        .unwrap_or(handoff);
                        None
                    }
                }
            }
        };
        if let Some(chat_id) = chat_id {
            let command = RunCommand {
                prompt: task.to_string(),
                chat_id: chat_id.clone(),
                workspace_id: handoff.workspace_id.clone(),
                ..RunCommand::default()
            };
            match start_run(&state, command).await {
                Ok(started) => {
                    handoff = cloud::set_handoff_run(
                        &state.harness_root,
                        &handoff.id,
                        Some(started.run_id),
                        None,
                        Some("Cloud run started.".to_string()),
                    )
                    .unwrap_or(handoff);
                }
                Err(error) => {
                    let (status, Json(body)) = error.into_http();
                    let detail = body
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error");
                    let message = format!(
                        "Handoff received, but the cloud run did not start (HTTP {}): {detail}",
                        status.as_u16()
                    );
                    handoff = cloud::set_handoff_run(
                        &state.harness_root,
                        &handoff.id,
                        None,
                        Some(message.clone()),
                        Some(message),
                    )
                    .unwrap_or(handoff);
                }
            }
        }
    }
    Ok(Json(json!({ "handoff": handoff })))
}

async fn agents_handler(State(state): State<ServerState>) -> Json<Value> {
    let Ok(store) = AgentStore::open(&state.harness_root).await else {
        return Json(json!({"agents": []}));
    };
    let records = store.list(None).await.unwrap_or_default();
    let mut agents = Vec::with_capacity(records.len());
    for record in records {
        let mut value = record.to_json();
        value["pendingMessages"] =
            json!(store.pending_messages_count(&record.id).await.unwrap_or(0));
        agents.push(value);
    }
    Json(json!({"agents": agents}))
}

async fn agent_handler(
    State(state): State<ServerState>,
    Path(agent_id): Path<String>,
) -> Json<Value> {
    let Ok(store) = AgentStore::open(&state.harness_root).await else {
        return Json(json!({"error": "agent store unavailable"}));
    };
    match store.get(&agent_id).await {
        Ok(Some(agent)) => {
            let pending = store.messages(&agent_id).await.unwrap_or_default();
            let history = store.messages_all(&agent_id).await.unwrap_or_default();
            let children = store
                .list(Some(&agent.id))
                .await
                .unwrap_or_default()
                .iter()
                .map(AgentRecord::to_json)
                .collect::<Vec<_>>();
            let mut value = agent.to_json();
            value["pendingMessages"] =
                json!(store.pending_messages_count(&agent.id).await.unwrap_or(0));
            Json(json!({
                "agent": value,
                "messages": pending,
                "history": history,
                "children": children,
            }))
        }
        Ok(None) => Json(json!({"error": "agent not found"})),
        Err(error) => Json(json!({"error": error.to_string()})),
    }
}

async fn agent_cancel_handler(
    State(state): State<ServerState>,
    Path(agent_id): Path<String>,
) -> Json<Value> {
    let Ok(store) = AgentStore::open(&state.harness_root).await else {
        return Json(json!({"error": "agent store unavailable"}));
    };
    let Ok(Some(agent)) = store.get(&agent_id).await else {
        return Json(json!({"error": "agent not found"}));
    };
    let mut cancelled = 0usize;
    let mut stack = vec![agent];
    while let Some(item) = stack.pop() {
        stark_core::cancel_agent_run(&item.id);
        let _ = store.set_status(&item.id, "cancelled", false).await;
        cancelled += 1;
        if let Ok(children) = store.list(Some(&item.id)).await {
            stack.extend(children);
        }
    }
    Json(json!({"ok": true, "cancelled": cancelled}))
}

#[derive(Debug, Deserialize, Default)]
struct JobListQuery {
    #[serde(rename = "sessionID", default)]
    session_id: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    descendants: Option<String>,
}

/// Refreshes registry shell/subagent rows from their producer stores
/// (shell records and durable agent records are authoritative for
/// liveness; registry mirrors can lag a daemon-side finish).
async fn refresh_job_statuses(
    state: &ServerState,
    registry: &stark_tools::job_registry::JobRegistry,
) {
    use stark_tools::job_registry::{JobKind, JobStatus};
    let agent_store = AgentStore::open(&state.harness_root).await.ok();
    for info in registry.all_infos() {
        let mapped = match info.kind {
            JobKind::Shell => {
                let Some(shell_id) = info.shell_id.as_deref() else {
                    continue;
                };
                let Ok(record) = state.shells.get(shell_id).await else {
                    continue;
                };
                match record.status.as_str() {
                    "running" => JobStatus::Running,
                    "killed" => JobStatus::Cancelled,
                    "exited" if record.exit == Some(0) || record.exit.is_none() => {
                        JobStatus::Completed
                    }
                    _ => JobStatus::Error,
                }
            }
            JobKind::Subagent => {
                let Some(child) = info.child_session_id.as_deref() else {
                    continue;
                };
                let Some(store) = agent_store.as_ref() else {
                    continue;
                };
                let Ok(Some(agent)) = store.by_chat(child).await else {
                    continue;
                };
                match agent.status.as_str() {
                    "completed" => JobStatus::Completed,
                    "failed" => JobStatus::Error,
                    "cancelled" | "interrupted" | "closed" => JobStatus::Cancelled,
                    _ => JobStatus::Running,
                }
            }
            _ => continue,
        };
        if mapped != info.status {
            registry.update(&info.id, mapped, None, None);
        }
    }
}

#[derive(Debug, Deserialize, Default)]
struct SessionStatsQuery {
    #[serde(default)]
    from: Option<i64>,
    #[serde(default)]
    to: Option<i64>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    timezone: Option<String>,
    #[serde(default)]
    tools: Option<String>,
}

fn stats_day_key(epoch_ms: i64) -> String {
    // UTC day grouping (upstream default timezone; named zones are
    // accepted and ignored — documented divergence).
    chrono::DateTime::from_timestamp_millis(epoch_ms)
        .map(|time| time.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

fn stats_longest_streak(days: &[String]) -> i64 {
    let ordinal = |day: &str| -> i64 {
        let parts: Vec<i64> = day.split('-').filter_map(|p| p.parse().ok()).collect();
        if parts.len() != 3 {
            return 0;
        }
        chrono::NaiveDate::from_ymd_opt(parts[0] as i32, parts[1] as u32, parts[2] as u32)
            .map(|date| date.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp() / 86_400)
            .unwrap_or(0)
    };
    let mut longest = 0i64;
    let mut current = 0i64;
    let mut previous: Option<i64> = None;
    for day in days {
        let ord = ordinal(day);
        current = if previous.is_some_and(|prev| ord - prev == 1) {
            current + 1
        } else {
            1
        };
        longest = longest.max(current);
        previous = Some(ord);
    }
    longest
}

fn stats_median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let middle = sorted.len() / 2;
    Some(if sorted.len().is_multiple_of(2) {
        (sorted[middle - 1] + sorted[middle]) / 2.0
    } else {
        sorted[middle]
    })
}

/// Upstream `session.stats` (experimental): aggregate session
/// activity, token usage, and tool reliability over a time range,
/// computed from the canonical rollouts (Stark's token records live
/// there; per-model token attribution follows the preceding assistant
/// message, and the `timezone` parameter is accepted but day grouping
/// is UTC — documented divergences).
async fn session_stats_handler(
    State(state): State<ServerState>,
    Query(query): Query<SessionStatsQuery>,
) -> Response {
    use stark_store::rollout::{ResponseItemPayload, RolloutItem};
    use std::collections::{HashMap, HashSet};

    let tool_mode = query.tools.as_deref().unwrap_or("summary");
    if !matches!(tool_mode, "none" | "summary" | "detail") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("invalid tools mode: {tool_mode}")})),
        )
            .into_response();
    }
    let now_ms = chrono::Utc::now().timestamp_millis();
    let to = query.to.unwrap_or(now_ms);
    if query.from.is_some_and(|from| from >= to) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid range: from must be before to"})),
        )
            .into_response();
    }

    // Collect (chat_id, is_root, lines) for every chat in scope.
    let agent_store = AgentStore::open(&state.harness_root).await.ok();
    let chats = state.store.all_chats().await;
    let mut scoped: Vec<(String, bool, Vec<stark_store::rollout::RolloutLine>)> = Vec::new();
    let mut earliest: Option<i64> = None;
    for chat in &chats {
        let Some(chat_id) = chat.get("id").and_then(Value::as_str) else {
            continue;
        };
        if let Some(project) = &query.project
            && chat
                .get("workspaceId")
                .or_else(|| chat.get("workspace_id"))
                .and_then(Value::as_str)
                != Some(project.as_str())
        {
            continue;
        }
        let Some(path) = stark_store::rollout::find_rollout(&state.harness_root, chat_id) else {
            continue;
        };
        let lines = stark_store::rollout::read_rollout(&path);
        let is_root = match (&agent_store, chat_id) {
            (Some(store), id) => store
                .by_chat(id)
                .await
                .ok()
                .flatten()
                .is_none_or(|agent| agent.parent_id.is_none()),
            _ => true,
        };
        for line in &lines {
            if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(&line.timestamp) {
                let ms = parsed.timestamp_millis();
                earliest = Some(earliest.map_or(ms, |min: i64| min.min(ms)));
            }
        }
        scoped.push((chat_id.to_string(), is_root, lines));
    }
    let from = query.from.unwrap_or_else(|| earliest.unwrap_or(to));
    if from >= to {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid range: from must be before to"})),
        )
            .into_response();
    }
    let in_range = |line: &stark_store::rollout::RolloutLine| -> Option<i64> {
        let ms = chrono::DateTime::parse_from_rfc3339(&line.timestamp)
            .ok()?
            .timestamp_millis();
        (from..to).contains(&ms).then_some(ms)
    };

    let mut sessions: HashSet<String> = HashSet::new();
    let mut subagents: HashSet<String> = HashSet::new();
    let mut prompts = 0i64;
    let mut steps = 0i64;
    let mut tokens = json!({"input": 0i64, "output": 0i64, "reasoning": 0i64, "cache": {"read": 0i64, "write": 0i64}});
    let mut cost = 0f64;
    let mut activity: HashMap<String, i64> = HashMap::new();
    // (provider, model, variant) -> aggregate
    let mut models: HashMap<(String, String, String), Value> = HashMap::new();
    let mut tool_totals =
        json!({"calls": 0i64, "succeeded": 0i64, "failed": 0i64, "unfinished": 0i64});
    let mut tool_detail: HashMap<String, (i64, i64, i64, i64, Vec<f64>)> = HashMap::new();

    let bump = |map: &mut Value, key: &str, by: i64| {
        let current = map.get(key).and_then(Value::as_i64).unwrap_or(0);
        map[key] = json!(current + by);
    };

    for (chat_id, is_root, lines) in &scoped {
        // Completed outputs keyed by call id for tool accounting.
        let mut outputs: HashMap<&str, (bool, i64)> = HashMap::new();
        for line in lines {
            if let RolloutItem::ResponseItem {
                payload:
                    ResponseItemPayload::FunctionCallOutput {
                        call_id, is_error, ..
                    },
                ..
            } = &line.item
                && let Some(ms) = in_range(line)
            {
                outputs.insert(call_id.as_str(), (*is_error, ms));
            }
        }
        let mut last_model_key: Option<(String, String, String)> = None;
        for line in lines {
            let Some(ms) = in_range(line) else { continue };
            match &line.item {
                RolloutItem::ResponseItem {
                    payload:
                        ResponseItemPayload::Message {
                            role,
                            provider,
                            model,
                            ..
                        },
                    ..
                } => {
                    if *is_root {
                        sessions.insert(chat_id.clone());
                    } else {
                        subagents.insert(chat_id.clone());
                    }
                    if role == "user" {
                        if *is_root {
                            prompts += 1;
                        }
                        last_model_key = None;
                    } else if role == "assistant" {
                        steps += 1;
                        *activity.entry(stats_day_key(ms)).or_insert(0) += 1;
                        last_model_key = match (provider, model) {
                            (Some(provider), Some(model))
                                if !provider.is_empty() && !model.is_empty() =>
                            {
                                let key = (provider.clone(), model.clone(), String::new());
                                let entry = models.entry(key.clone()).or_insert_with(|| {
                                    json!({
                                        "model": {"providerID": provider, "id": model},
                                        "steps": 0i64,
                                        "tokens": {"input": 0i64, "output": 0i64, "reasoning": 0i64, "cache": {"read": 0i64, "write": 0i64}},
                                        "cost": 0f64,
                                    })
                                });
                                entry["steps"] = json!(entry["steps"].as_i64().unwrap_or(0) + 1);
                                Some(key)
                            }
                            _ => None,
                        };
                    }
                }
                RolloutItem::TokenUsageRecord { payload } => {
                    bump(&mut tokens, "input", payload.input_tokens as i64);
                    bump(&mut tokens, "output", payload.output_tokens as i64);
                    bump(
                        &mut tokens,
                        "reasoning",
                        payload.reasoning_tokens.unwrap_or(0) as i64,
                    );
                    let read = tokens["cache"]["read"].as_i64().unwrap_or(0)
                        + payload.cached_tokens.unwrap_or(0) as i64;
                    tokens["cache"]["read"] = json!(read);
                    let record_cost = payload.cost.unwrap_or(0.0);
                    cost += record_cost;
                    if let Some(key) = &last_model_key
                        && let Some(entry) = models.get_mut(key)
                    {
                        bump(&mut entry["tokens"], "input", payload.input_tokens as i64);
                        bump(&mut entry["tokens"], "output", payload.output_tokens as i64);
                        bump(
                            &mut entry["tokens"],
                            "reasoning",
                            payload.reasoning_tokens.unwrap_or(0) as i64,
                        );
                        let entry_read = entry["tokens"]["cache"]["read"].as_i64().unwrap_or(0)
                            + payload.cached_tokens.unwrap_or(0) as i64;
                        entry["tokens"]["cache"]["read"] = json!(entry_read);
                        entry["cost"] = json!(entry["cost"].as_f64().unwrap_or(0.0) + record_cost);
                    }
                }
                RolloutItem::ResponseItem {
                    payload: ResponseItemPayload::FunctionCall { call_id, name, .. },
                    ..
                } => {
                    let (succeeded, failed, duration) = match outputs.get(call_id.as_str()) {
                        Some((is_error, done_ms)) => {
                            (!*is_error, *is_error, Some((done_ms - ms) as f64))
                        }
                        None => (false, false, None),
                    };
                    bump(&mut tool_totals, "calls", 1);
                    if succeeded {
                        bump(&mut tool_totals, "succeeded", 1);
                    } else if failed {
                        bump(&mut tool_totals, "failed", 1);
                    } else {
                        bump(&mut tool_totals, "unfinished", 1);
                    }
                    if tool_mode == "detail" {
                        let entry = tool_detail.entry(name.clone()).or_default();
                        entry.0 += 1;
                        if succeeded {
                            entry.1 += 1;
                        } else if failed {
                            entry.2 += 1;
                        } else {
                            entry.3 += 1;
                        }
                        if let Some(duration) = duration {
                            entry.4.push(duration);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut days: Vec<(String, i64)> = activity.into_iter().collect();
    days.sort();
    let streak = stats_longest_streak(&days.iter().map(|(day, _)| day.clone()).collect::<Vec<_>>());
    let mut model_rows: Vec<Value> = models.into_values().collect();
    model_rows.sort_by(|a, b| {
        let total = |row: &Value| {
            let t = &row["tokens"];
            t["input"].as_i64().unwrap_or(0)
                + t["output"].as_i64().unwrap_or(0)
                + t["reasoning"].as_i64().unwrap_or(0)
                + t["cache"]["read"].as_i64().unwrap_or(0)
                + t["cache"]["write"].as_i64().unwrap_or(0)
        };
        total(b).cmp(&total(a))
    });
    let tools_json = match tool_mode {
        "none" => json!({"mode": "none"}),
        "summary" => json!({"mode": "summary", "totals": tool_totals}),
        _ => {
            let mut usage: Vec<Value> = tool_detail
                .into_iter()
                .map(
                    |(name, (calls, succeeded, failed, unfinished, durations))| {
                        let mut row = json!({
                            "name": name,
                            "calls": calls,
                            "succeeded": succeeded,
                            "failed": failed,
                            "unfinished": unfinished,
                        });
                        if let Some(p50) = stats_median(&durations) {
                            row["durationP50"] = json!(p50);
                        }
                        row
                    },
                )
                .collect();
            usage.sort_by_key(|row| -(row["calls"].as_i64().unwrap_or(0)));
            json!({"mode": "detail", "totals": tool_totals, "usage": usage})
        }
    };
    Json(json!({
        "data": {
            "range": {"from": from, "to": to},
            "sessions": sessions.len(),
            "subagents": subagents.len(),
            "prompts": prompts,
            "steps": steps,
            "tokens": tokens,
            "cost": cost,
            "tools": tools_json,
            "activeDays": days.len(),
            "streak": streak,
            "activity": days.iter().map(|(date, day_steps)| json!({"date": date, "steps": day_steps})).collect::<Vec<_>>(),
            "models": model_rows,
        }
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Persistent PTY (experimental) — upstream handlers/persistent-pty.ts over
// the stark-tools PersistentPtyService.
// DIVERGES FROM vendor/opencode
// (packages/server/src/handlers/persistent-pty.ts): Stark has no server
// auth layer, so the WS connect ticket is the only gate when present
// (upstream additionally falls back to ServerAuth — absent here).

fn pty_error_response(error: stark_tools::persistent_pty::PtyServiceError) -> Response {
    use stark_tools::persistent_pty::PtyServiceError;
    match error {
        PtyServiceError::NotFound(id) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("PTY session not found: {id}")})),
        )
            .into_response(),
        PtyServiceError::InvalidCwd(_, message) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": message, "kind": "invalid_cwd", "field": "cwd"})),
        )
            .into_response(),
        other => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": other.to_string(), "service": "opencode-pty"})),
        )
            .into_response(),
    }
}

fn pty_origin_allowed(headers: &HeaderMap) -> bool {
    // Upstream: no Origin always allowed; same-host Origin allowed;
    // otherwise the CORS allowlist decides. Stark has no CORS allowlist
    // config: loopback origins (desktop web) count as same-host.
    let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    else {
        return true;
    };
    let Ok(url) = url::Url::parse(origin) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default();
    if headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == url.host_str().unwrap_or_default())
    {
        return true;
    }
    matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1")
}

#[derive(Debug, Deserialize, Default)]
struct PtyReadQuery {
    #[serde(default)]
    lines: Option<u16>,
}

async fn persistent_pty_read_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Query(query): Query<PtyReadQuery>,
) -> Response {
    if query.lines == Some(0) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "lines must be an integer between 1 and 65535"})),
        )
            .into_response();
    }
    match state.persistent_ptys.read(&session_id, query.lines).await {
        Ok(Some(read)) => Json(json!({
            "data": {
                "ptyID": read.pty_id,
                "title": read.title,
                "cwd": read.cwd,
                "foregroundProcess": read.foreground_process,
                "screen": {
                    "text": read.text,
                    "cols": read.cols,
                    "rows": read.rows,
                    "cursor": {"x": read.cursor_x, "y": read.cursor_y},
                },
            }
        }))
        .into_response(),
        Ok(None) => Json(json!({"data": Value::Null})).into_response(),
        Err(error) => pty_error_response(error),
    }
}

async fn persistent_pty_list_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
) -> Response {
    match state.persistent_ptys.list(Some(&session_id)).await {
        Ok(items) => Json(json!({
            "data": items.iter().map(|info| info.to_json()).collect::<Vec<_>>()
        }))
        .into_response(),
        Err(error) => pty_error_response(error),
    }
}

#[derive(Debug, Deserialize, Default)]
struct PersistentPtySizeInput {
    cols: u16,
    rows: u16,
}

#[derive(Debug, Deserialize)]
struct PersistentPtyCreateRequest {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    env: std::collections::HashMap<String, String>,
    #[serde(default)]
    size: Option<PersistentPtySizeInput>,
}

async fn persistent_pty_create_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Json(request): Json<PersistentPtyCreateRequest>,
) -> Response {
    let input = stark_tools::persistent_pty::CreatePtyInput {
        command: request.command,
        args: request.args,
        cwd: request.cwd.map(PathBuf::from),
        title: request.title,
        env: request.env,
        cols: request.size.as_ref().map(|size| size.cols),
        rows: request.size.as_ref().map(|size| size.rows),
    };
    match state.persistent_ptys.create(&session_id, input).await {
        Ok(info) => Json(json!({"data": info.to_json()})).into_response(),
        Err(error) => pty_error_response(error),
    }
}

async fn persistent_pty_get_handler(
    State(state): State<ServerState>,
    Path(pty_id): Path<String>,
) -> Response {
    match state.persistent_ptys.get(&pty_id).await {
        Ok(info) => Json(json!({"data": info.to_json()})).into_response(),
        Err(error) => pty_error_response(error),
    }
}

async fn persistent_pty_update_handler(
    State(state): State<ServerState>,
    Path(pty_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    // Upstream update: resize when size present, rename when the title
    // key is present (null clears), otherwise re-read.
    let attachment_id = request
        .get("attachmentID")
        .and_then(Value::as_str)
        .map(str::to_string);
    let size = request.get("size").and_then(|size| {
        Some((
            size.get("cols")?.as_u64()? as u16,
            size.get("rows")?.as_u64()? as u16,
        ))
    });
    let title_present = request.get("title").is_some();
    let title = request
        .get("title")
        .and_then(|value| value.as_str().map(str::to_string));
    let input = stark_tools::persistent_pty::UpdateTerminalInput {
        title: title_present.then_some(title),
        size,
        attachment_id,
    };
    match state.persistent_ptys.update(&pty_id, input).await {
        Ok(info) => Json(json!({"data": info.to_json()})).into_response(),
        Err(error) => pty_error_response(error),
    }
}

async fn persistent_pty_snapshot_handler(
    State(state): State<ServerState>,
    Path(pty_id): Path<String>,
) -> Response {
    match state.persistent_ptys.snapshot(&pty_id).await {
        Ok(snapshot) => Json(json!({
            "data": {
                "info": snapshot.info.to_json(),
                "text": snapshot.text,
                // Base64 like the daemon wire/resized events (upstream
                // Snapshot.checkpoint is a Uint8Array; the daemon
                // checkpoint itself is a Stark text-model state, not a
                // ghostty checkpoint — see pty_daemon module docs).
                "checkpoint": stark_tools::persistent_pty::base64_encode(&snapshot.checkpoint),
                "cursor": {"x": snapshot.cursor_x, "y": snapshot.cursor_y},
            }
        }))
        .into_response(),
        Err(error) => pty_error_response(error),
    }
}

async fn persistent_pty_remove_handler(
    State(state): State<ServerState>,
    Path(pty_id): Path<String>,
) -> Response {
    match state.persistent_ptys.remove(&pty_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => pty_error_response(error),
    }
}

async fn persistent_pty_shutdown_handler(State(state): State<ServerState>) -> Response {
    match state.persistent_ptys.shutdown().await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => pty_error_response(error),
    }
}

async fn persistent_pty_handoff_handler(State(state): State<ServerState>) -> Response {
    // Trimmed upstream flow: suspend Code Mode scripts first (their
    // saving eats the client budget, leaving the daemon 1s), then
    // prepare the daemon ticket; concurrent-call dedupe and the
    // discard-on-failure reset are not replicated (documented in
    // job_registry-adjacent divergence notes; service.handoff_prepared
    // exists for clients that cache).
    let saved_count = stark_tools::suspend_code_mode_jobs(&state.harness_root).await;
    let prepared = if saved_count > 0 {
        match tokio::time::timeout(Duration::from_secs(1), state.persistent_ptys.handoff()).await {
            Ok(result) => result,
            Err(_) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({
                        "error": "process daemon handoff preparation timed out",
                        "service": "opencode-pty",
                    })),
                )
                    .into_response();
            }
        }
    } else {
        state.persistent_ptys.handoff().await
    };
    match prepared {
        Ok(handoff) => {
            if let Some(handoff) = &handoff {
                persist_pty_handoff(&state.harness_root, handoff);
            }
            Json(json!({"handoff": handoff})).into_response()
        }
        Err(error) => pty_error_response(error),
    }
}

async fn persistent_pty_connect_token_handler(
    State(state): State<ServerState>,
    Path(pty_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let header_ok = headers
        .get("x-opencode-ticket")
        .and_then(|value| value.to_str().ok())
        == Some("1");
    if !header_ok || !pty_origin_allowed(&headers) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "Invalid persistent PTY connect token request"})),
        )
            .into_response();
    }
    if let Err(error) = state.persistent_ptys.get(&pty_id).await {
        return pty_error_response(error);
    }
    let ticket = state
        .pty_tickets
        .issue_for(PTY_TICKET_KIND_PERSISTENT, &pty_id);
    Json(json!({
        "data": {"ticket": ticket, "expires_in": PTY_TICKET_TTL.as_secs()}
    }))
    .into_response()
}

async fn persistent_pty_connect_handler(
    State(state): State<ServerState>,
    Path(pty_id): Path<String>,
    Query(params): Query<std::collections::HashMap<String, String>>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
    headers: HeaderMap,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> Response {
    use stark_tools::persistent_pty::{AttachInput, AttachmentRole};
    if !pty_origin_allowed(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Some(ticket) = single_search_param(raw_query.as_deref(), "ticket")
        && !state
            .pty_tickets
            .consume_for(PTY_TICKET_KIND_PERSISTENT, &ticket, &pty_id)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let cursor: u64 = match params.get("cursor") {
        Some(raw) => match raw.parse() {
            Ok(cursor) => cursor,
            Err(_) => return StatusCode::BAD_REQUEST.into_response(),
        },
        None => 0,
    };
    let role = if params.get("role").is_some_and(|value| value == "observer") {
        AttachmentRole::Observer
    } else {
        AttachmentRole::Controller
    };
    let framed_input = params
        .get("input_protocol")
        .is_some_and(|value| value == "1");
    let attachment_id = params
        .get("attachment_id")
        .cloned()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let takeover = params.get("takeover").is_some_and(|value| value == "true");
    let service = state.persistent_ptys.clone();
    ws.on_upgrade(move |socket| async move {
        use axum::extract::ws::Message;
        use futures_util::{SinkExt, StreamExt};

        let mut attachment = match service
            .attach(
                &pty_id,
                AttachInput {
                    cursor,
                    attachment_id: attachment_id.clone(),
                    role,
                    takeover,
                },
            )
            .await
        {
            Ok(attachment) => attachment,
            Err(_) => return,
        };
        let (mut sender, mut receiver) = socket.split();
        let role_name = match attachment.role {
            AttachmentRole::Controller => "controller",
            AttachmentRole::Observer => "observer",
        };
        let attached = json!({
            "type": "attached",
            "attachmentID": attachment_id,
            "inputProtocol": if framed_input { 1 } else { 0 },
            "info": attachment.info.to_json(),
            "role": role_name,
            "generation": attachment.generation,
            "replay": {
                "requestedOffset": attachment.replay.requested_offset,
                "availableOffset": attachment.replay.available_offset,
                "endOffset": attachment.replay.end_offset,
                "truncated": attachment.replay.truncated,
            },
        });
        if sender
            .send(Message::Text(attached.to_string().into()))
            .await
            .is_err()
        {
            attachment.detach();
            return;
        }
        if !attachment.replay.bytes.is_empty() {
            let replay = attachment.replay.bytes.clone();
            if sender.send(Message::Binary(replay.into())).await.is_err() {
                attachment.detach();
                return;
            }
        }
        let end_offset = attachment.replay.end_offset;
        if sender
            .send(Message::Text(
                json!({"type": "replay_complete", "endOffset": end_offset})
                    .to_string()
                    .into(),
            ))
            .await
            .is_err()
        {
            attachment.detach();
            return;
        }
        let info_cols = attachment.info.size_cols;
        let info_rows = attachment.info.size_rows;
        // Move the event receiver out (dummy replaced; detach handle stays).
        let mut events = std::mem::replace(&mut attachment.events, tokio::sync::mpsc::channel(1).1);
        let outbound = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                use stark_tools::persistent_pty::StreamEvent;
                let message = match event {
                    StreamEvent::Output { data, .. } => Message::Binary(data.into()),
                    StreamEvent::Resized {
                        cols,
                        rows,
                        generation,
                        checkpoint,
                    } => Message::Text(
                        json!({
                            "type": "resized",
                            "cols": cols,
                            "rows": rows,
                            "generation": generation,
                            "checkpoint": stark_tools::persistent_pty::base64_encode(&checkpoint),
                        })
                        .to_string()
                        .into(),
                    ),
                    StreamEvent::ControllerChanged {
                        attachment_id,
                        generation,
                    } => {
                        let mut frame = json!({
                            "type": "controller_changed",
                            "generation": generation,
                        });
                        if let Some(id) = attachment_id {
                            frame["attachmentID"] = json!(id);
                        }
                        Message::Text(frame.to_string().into())
                    }
                    StreamEvent::TitleChanged { title } => Message::Text(
                        json!({"type": "title_changed", "title": title})
                            .to_string()
                            .into(),
                    ),
                    StreamEvent::ForegroundProcessChanged { process } => Message::Text(
                        json!({"type": "foreground_process_changed", "process": process})
                            .to_string()
                            .into(),
                    ),
                    StreamEvent::Exited(exit) => {
                        let mut frame = json!({
                            "type": "exited",
                            "finalOffset": exit.final_offset,
                        });
                        if let Some(code) = exit.exit_code {
                            frame["exitCode"] = json!(code);
                        }
                        if sender
                            .send(Message::Text(frame.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        let _ = sender
                            .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                                code: 1000,
                                reason: "".into(),
                            })))
                            .await;
                        break;
                    }
                };
                if sender.send(message).await.is_err() {
                    break;
                }
            }
        });
        while let Some(Ok(message)) = receiver.next().await {
            let data: Vec<u8> = match message {
                Message::Binary(data) => data.to_vec(),
                Message::Text(text) => text.to_string().into_bytes(),
                Message::Close(_) => break,
                _ => continue,
            };
            if framed_input {
                match stark_tools::persistent_pty::parse_framed_input(&data) {
                    Some((0, cols, rows, _)) => {
                        let _ = service.control(&pty_id, &attachment_id, cols, rows).await;
                    }
                    Some((1, cols, rows, payload)) => {
                        let payload = payload.to_vec();
                        let _ = service
                            .input(&pty_id, &attachment_id, cols, rows, &payload)
                            .await;
                    }
                    _ => {}
                }
            } else {
                let _ = service
                    .input(&pty_id, &attachment_id, info_cols, info_rows, &data)
                    .await;
            }
        }
        outbound.abort();
        attachment.detach();
    })
    .into_response()
}

// ---------------------------------------------------------------------------
// Session surface (`/api/session/*`) mapped onto Stark chats: a chat is
// the session, workspace_id is the project, parent_chat_id the parent
// session. Shapes follow upstream PublicSessionInfo / message unions;
// Stark-specific fields (mode, pinned, agent_hash) are not exposed.

fn session_ms(value: &Value) -> i64 {
    value
        .as_str()
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|parsed| parsed.timestamp_millis())
        .unwrap_or(0)
}

fn session_model_ref(model: &str, active_provider: &str) -> Option<Value> {
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    let (head, variant) = match model.split_once('#') {
        Some((head, variant)) => (head, Some(variant.to_string())),
        None => (model, None),
    };
    let (provider, id) = match head.split_once('/') {
        Some((provider, id)) => (provider.to_string(), id.to_string()),
        None => (active_provider.to_string(), head.to_string()),
    };
    let mut reference = json!({"providerID": provider, "id": id});
    if let Some(variant) = variant.filter(|variant| !variant.is_empty()) {
        reference["variant"] = json!(variant);
    }
    Some(reference)
}

fn session_model_string(model: Option<&Value>) -> String {
    let Some(model) = model else {
        return String::new();
    };
    let provider = model
        .get("providerID")
        .and_then(Value::as_str)
        .unwrap_or("");
    let id = model.get("id").and_then(Value::as_str).unwrap_or("");
    let variant = model.get("variant").and_then(Value::as_str).unwrap_or("");
    let base = match (provider.is_empty(), id.is_empty()) {
        (true, _) => id.to_string(),
        (_, true) => provider.to_string(),
        _ => format!("{provider}/{id}"),
    };
    if variant.is_empty() {
        base
    } else {
        format!("{base}#{variant}")
    }
}

fn session_rollout_usage(harness_root: &std::path::Path, chat_id: &str) -> (Value, f64) {
    use stark_store::rollout::RolloutItem;
    let mut tokens = json!({"input": 0i64, "output": 0i64, "reasoning": 0i64, "cache": {"read": 0i64, "write": 0i64}});
    let mut cost = 0f64;
    let Some(path) = stark_store::rollout::find_rollout(harness_root, chat_id) else {
        return (tokens, cost);
    };
    for line in stark_store::rollout::read_rollout(&path) {
        if let RolloutItem::TokenUsageRecord { payload } = line.item {
            tokens["input"] =
                json!(tokens["input"].as_i64().unwrap_or(0) + payload.input_tokens as i64);
            tokens["output"] =
                json!(tokens["output"].as_i64().unwrap_or(0) + payload.output_tokens as i64);
            tokens["reasoning"] = json!(
                tokens["reasoning"].as_i64().unwrap_or(0)
                    + payload.reasoning_tokens.unwrap_or(0) as i64
            );
            tokens["cache"]["read"] = json!(
                tokens["cache"]["read"].as_i64().unwrap_or(0)
                    + payload.cached_tokens.unwrap_or(0) as i64
            );
            cost += payload.cost.unwrap_or(0.0);
        }
    }
    (tokens, cost)
}

/// `session_info` plus the goal plugin's state (upstream clients read
/// it via the `opencode.goal` RPC `get`; Stark surfaces it on the\n/// single-session reads until the RPC host lands in Phase 11).
async fn session_info_with_goal(
    state: &ServerState,
    row: &Value,
    role: Option<&str>,
    provider: &str,
) -> Value {
    let mut info = session_info(&state.harness_root, row, role, provider);
    if let Some(id) = row.get("id").and_then(Value::as_str)
        && let Some(goal) = stark_core::plugins::goal_read(&state.store, id).await
    {
        info["goal"] = serde_json::to_value(goal).unwrap_or(Value::Null);
    }
    info
}

fn session_info(
    harness_root: &std::path::Path,
    row: &Value,
    agent_role: Option<&str>,
    active_provider: &str,
) -> Value {
    // Rows come in two shapes: get_chat (camelCase) and all_chats
    // (snake_case columns). Accept both.
    let field = |camel: &str, snake: &str| row.get(camel).or_else(|| row.get(snake));
    let chat_id = row.get("id").and_then(Value::as_str).unwrap_or_default();
    let (tokens, cost) = session_rollout_usage(harness_root, chat_id);
    let workspace_id = field("workspaceId", "workspace_id")
        .cloned()
        .unwrap_or(Value::Null);
    let mut info = json!({
        "id": chat_id,
        "projectID": workspace_id,
        "cost": cost,
        "tokens": tokens,
        "time": {
            "created": session_ms(field("createdAt", "created_at").unwrap_or(&Value::Null)),
            "updated": session_ms(field("updatedAt", "updated_at").unwrap_or(&Value::Null)),
        },
        "location": {
            "directory": field("workspacePath", "workspace_path").cloned().unwrap_or(Value::Null),
            "workspaceID": workspace_id,
        },
    });
    if let Some(parent) = field("parentChatId", "parent_chat_id")
        .and_then(Value::as_str)
        .filter(|parent| !parent.is_empty())
    {
        info["parentID"] = json!(parent);
    }
    if let Some(viewed) = field("viewedAt", "viewed_at") {
        info["time"]["viewed"] = json!(session_ms(viewed));
    }
    if let Some(archived) = field("archivedAt", "archived_at")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        info["time"]["archived"] = json!(session_ms(&Value::String(archived.to_string())));
    }
    if let Some(metadata) = field("metadata", "metadata_json") {
        info["metadata"] = metadata.clone();
    }
    if let Some(permissions) = field("permissions", "permissions_json") {
        info["permissions"] = permissions.clone();
    }
    if let Some(title) = row
        .get("title")
        .and_then(Value::as_str)
        .filter(|title| !title.is_empty())
    {
        info["title"] = json!(title);
    }
    let agent = agent_role
        .filter(|agent| !agent.is_empty())
        .or_else(|| field("agentKey", "agent_key").and_then(Value::as_str));
    if let Some(agent) = agent {
        info["agent"] = json!(agent);
    }
    if let Some(model) = row
        .get("model")
        .and_then(Value::as_str)
        .and_then(|model| session_model_ref(model, active_provider))
    {
        info["model"] = model;
    }
    info
}

async fn session_row(
    state: &ServerState,
    chat_id: &str,
) -> Result<Value, (StatusCode, Json<Value>)> {
    match state.store.get_chat(chat_id).await {
        Ok(Some(row)) => Ok(row),
        Ok(None) => Err(not_found(format!("session not found: {chat_id}"))),
        Err(error) => Err(bad_request(error.to_string())),
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

fn session_cursor_encode(id: &str, dir: &str, order: &str) -> String {
    let payload =
        serde_json::to_string(&json!({"id": id, "dir": dir, "order": order})).unwrap_or_default();
    hex_encode(payload.as_bytes())
}

fn session_cursor_decode(cursor: &str) -> Option<(String, String, String)> {
    let bytes = hex_decode(cursor)?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    Some((
        value.get("id")?.as_str()?.to_string(),
        value.get("dir")?.as_str()?.to_string(),
        value.get("order")?.as_str()?.to_string(),
    ))
}

/// SQL-LIKE match (`%` any run, `_` any single char), case-insensitive.
fn session_like_match(pattern: &str, text: &str) -> bool {
    fn inner(pattern: &[char], text: &[char]) -> bool {
        if pattern.is_empty() {
            return text.is_empty();
        }
        match pattern[0] {
            '%' => (0..=text.len()).any(|skip| inner(&pattern[1..], &text[skip..])),
            '_' => !text.is_empty() && inner(&pattern[1..], &text[1..]),
            wanted => {
                !text.is_empty()
                    && text[0].eq_ignore_ascii_case(&wanted)
                    && inner(&pattern[1..], &text[1..])
            }
        }
    }
    let pattern: Vec<char> = pattern.chars().collect();
    inner(&pattern, &text.chars().collect::<Vec<_>>())
}

#[derive(Debug, Deserialize, Default)]
struct SessionListQuery {
    #[serde(default)]
    limit: Option<u64>,
    #[serde(default)]
    order: Option<String>,
    #[serde(default)]
    search: Option<String>,
    #[serde(default)]
    parent_id: Option<String>,
    #[serde(default)]
    archived: Option<String>,
    #[serde(default)]
    directory: Option<String>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    subpath: Option<String>,
    #[serde(default)]
    cursor: Option<String>,
}

async fn session_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<SessionListQuery>,
) -> Response {
    // Cursor carries its own order (upstream); other filters are
    // re-applied from this request (documented simplification).
    let decoded_cursor = match &query.cursor {
        Some(cursor) => match session_cursor_decode(cursor) {
            Some(decoded) => Some(decoded),
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "invalid cursor"})),
                )
                    .into_response();
            }
        },
        None => None,
    };
    let order = decoded_cursor
        .as_ref()
        .map(|(_, _, order)| order.clone())
        .or_else(|| query.order.clone())
        .unwrap_or_else(|| "desc".to_string());
    let limit = query.limit.unwrap_or(50).clamp(1, 500) as usize;

    let agent_roles: std::collections::HashMap<String, String> =
        match AgentStore::open(&state.harness_root).await {
            Ok(store) => store
                .list(None)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|agent| (agent.chat_id, agent.role))
                .collect(),
            Err(_) => Default::default(),
        };

    let mut rows = state.store.all_chats().await;
    match query.archived.as_deref() {
        Some("true") => {
            rows.retain(|row| {
                row.get("archivedAt")
                    .or_else(|| row.get("archived_at"))
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty())
            });
        }
        Some("false") => {
            rows.retain(|row| {
                row.get("archivedAt")
                    .or_else(|| row.get("archived_at"))
                    .and_then(Value::as_str)
                    .is_none_or(|text| text.is_empty())
            });
        }
        _ => {}
    }
    // all_chats rows are camelCase (workspaceId/workspacePath/
    // parentChatId/createdAt); accept snake_case too for safety.
    if let Some(project) = &query.project {
        rows.retain(|row| {
            row.get("workspaceId")
                .or_else(|| row.get("workspace_id"))
                .and_then(Value::as_str)
                == Some(project.as_str())
        });
    }
    if let Some(directory) = &query.directory {
        rows.retain(|row| {
            row.get("workspacePath")
                .or_else(|| row.get("workspace_path"))
                .and_then(Value::as_str)
                == Some(directory.as_str())
        });
    }
    if let Some(parent_id) = &query.parent_id {
        if parent_id == "null" {
            rows.retain(|row| {
                row.get("parentChatId")
                    .or_else(|| row.get("parent_chat_id"))
                    .and_then(Value::as_str)
                    .is_none_or(|parent| parent.is_empty())
            });
        } else {
            rows.retain(|row| {
                row.get("parentChatId")
                    .or_else(|| row.get("parent_chat_id"))
                    .and_then(Value::as_str)
                    == Some(parent_id.as_str())
            });
        }
    }
    if let Some(search) = &query.search {
        rows.retain(|row| {
            row.get("title")
                .and_then(Value::as_str)
                .is_some_and(|title| session_like_match(search, title))
        });
    }
    rows.sort_by(|a, b| {
        let left = a
            .get("createdAt")
            .or_else(|| a.get("created_at"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let right = b
            .get("createdAt")
            .or_else(|| b.get("created_at"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if order == "asc" {
            left.cmp(right)
        } else {
            right.cmp(left)
        }
    });

    let (start, end) = match &decoded_cursor {
        Some((anchor_id, dir, _)) => {
            let Some(index) = rows
                .iter()
                .position(|row| row.get("id").and_then(Value::as_str) == Some(anchor_id.as_str()))
            else {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "invalid cursor"})),
                )
                    .into_response();
            };
            if dir == "prev" {
                (index.saturating_sub(limit), index)
            } else {
                (index + 1, (index + 1 + limit).min(rows.len()))
            }
        }
        None => (0, limit.min(rows.len())),
    };
    let page = &rows[start..end];
    let active_provider = state.config.active_provider();
    let data: Vec<Value> = page
        .iter()
        .map(|row| {
            let id = row.get("id").and_then(Value::as_str).unwrap_or_default();
            session_info(
                &state.harness_root,
                row,
                agent_roles.get(id).map(|role| role.as_str()),
                &active_provider,
            )
        })
        .collect();
    let mut cursor = json!({});
    if start > 0 {
        cursor["previous"] = json!(session_cursor_encode(
            rows[start]
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            "prev",
            &order,
        ));
    }
    if end < rows.len() {
        cursor["next"] = json!(session_cursor_encode(
            rows[end - 1]
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            "next",
            &order,
        ));
    }
    Json(json!({"data": data, "cursor": cursor})).into_response()
}

#[derive(Debug, Deserialize, Default)]
struct SessionCreateRequest {
    #[serde(default)]
    id: Option<String>,
    #[serde(rename = "parentID", default)]
    parent_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    model: Option<Value>,
    #[serde(default)]
    location: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    metadata: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    permissions: Option<Value>,
}

fn session_resolve_workspace(
    state: &ServerState,
    directory: &std::path::Path,
    workspace_id: Option<&str>,
) -> (String, PathBuf) {
    if let Some(id) = workspace_id
        && let Some(record) = state.registry.get(id)
    {
        return (record.id, PathBuf::from(record.path));
    }
    if let Some(record) = state.registry.find_by_path(&directory.to_string_lossy()) {
        return (record.id, PathBuf::from(record.path));
    }
    if directory == state.harness_root.as_path() {
        return ("ws-harness".to_string(), directory.to_path_buf());
    }
    match state.registry.add(&directory.to_string_lossy(), "") {
        Ok(record) => (record.id, PathBuf::from(record.path)),
        Err(_) => ("ws-harness".to_string(), directory.to_path_buf()),
    }
}

async fn session_create_handler(
    State(state): State<ServerState>,
    Json(request): Json<SessionCreateRequest>,
) -> Response {
    let model = session_model_string(request.model.as_ref());
    let active_provider = state.config.active_provider();
    let chat_id = if let Some(parent_id) = &request.parent_id {
        let parent = match session_row(&state, parent_id).await {
            Ok(row) => row,
            Err(response) => return response.into_response(),
        };
        let workspace_id = parent
            .get("workspace_id")
            .and_then(Value::as_str)
            .unwrap_or("ws-harness")
            .to_string();
        let workspace_path = parent
            .get("workspace_path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        // Upstream FolderNotFoundError: parent session folder gone.
        if !workspace_path.is_empty() && !std::path::Path::new(&workspace_path).is_dir() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "_tag": "InvalidRequestError",
                    "message": format!(
                        "Session folder {workspace_path} no longer exists. Move this session to an existing folder with session.move or recreate it, then retry."
                    ),
                })),
            )
                .into_response();
        }
        let title = request.title.clone().unwrap_or_default();
        match state
            .store
            .create_child_chat(&workspace_id, &workspace_path, &title, &model, parent_id)
            .await
        {
            Ok(created) => created
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            Err(error) => return bad_request(error.to_string()).into_response(),
        }
    } else if let Some(id) = &request.id
        && state.store.get_chat(id).await.ok().flatten().is_some()
    {
        // Idempotent create: an existing session ID returns unchanged.
        id.clone()
    } else {
        let directory = request
            .location
            .as_ref()
            .and_then(|location| location.get("directory"))
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .unwrap_or_else(|| state.harness_root.clone());
        let location_workspace = request
            .location
            .as_ref()
            .and_then(|location| location.get("workspaceID"))
            .and_then(Value::as_str);
        let (workspace_id, workspace_path) =
            session_resolve_workspace(&state, &directory, location_workspace);
        let chat_id = request.id.clone().unwrap_or_else(|| {
            format!("chat-{}", &uuid::Uuid::new_v4().simple().to_string()[..12])
        });
        let title = request
            .title
            .clone()
            .unwrap_or_else(|| "New session".to_string());
        if let Err(error) = state
            .store
            .ensure_chat(
                &chat_id,
                &workspace_id,
                &workspace_path.to_string_lossy(),
                &model,
                &title,
            )
            .await
        {
            return bad_request(error.to_string()).into_response();
        }
        chat_id
    };
    if let Some(agent) = &request.agent {
        let _ = state.store.set_chat_agent(&chat_id, agent).await;
    }
    match session_row(&state, &chat_id).await {
        Ok(row) => {
            let role = row
                .get("agent_key")
                .and_then(Value::as_str)
                .map(str::to_string);
            Json(json!({
                "data": session_info_with_goal(&state, &row, role.as_deref(), &active_provider).await
            }))
            .into_response()
        }
        Err(response) => response.into_response(),
    }
}

async fn session_get_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
) -> Response {
    match session_row(&state, &session_id).await {
        Ok(row) => {
            let active_provider = state.config.active_provider();
            let role = row
                .get("agent_key")
                .and_then(Value::as_str)
                .map(str::to_string);
            Json(json!({
                "data": session_info_with_goal(&state, &row, role.as_deref(), &active_provider).await
            }))
            .into_response()
        }
        Err(response) => response.into_response(),
    }
}

fn revert_error_response(error: revert::RevertError) -> Response {
    match error {
        revert::RevertError::SessionNotFound(id) => {
            not_found(format!("session not found: {id}")).into_response()
        }
        revert::RevertError::MessageNotFound {
            session_id,
            message_id,
        } => not_found(format!(
            "message {message_id} not found in session {session_id}"
        ))
        .into_response(),
        revert::RevertError::Busy(id) => (
            StatusCode::CONFLICT,
            Json(json!({"error": format!("session {id} is busy")})),
        )
            .into_response(),
        revert::RevertError::TurnRange { field, message } => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": message, "field": field})),
        )
            .into_response(),
        revert::RevertError::Invalid(message) => bad_request(message).into_response(),
    }
}

async fn session_exists(state: &ServerState, session_id: &str) -> bool {
    state
        .store
        .get_chat(session_id)
        .await
        .ok()
        .flatten()
        .is_some()
}

fn session_busy(state: &ServerState, session_id: &str) -> bool {
    state.runs.is_running(session_id) || stark_core::child_run_active(session_id)
}

async fn revert_stage_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let message_id = request
        .get("messageID")
        .and_then(Value::as_str)
        .unwrap_or("");
    if message_id.is_empty() {
        return bad_request("messageID is required".to_string()).into_response();
    }
    let apply_files = request
        .get("files")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    match revert::stage_revert(&state, &session_id, message_id, apply_files).await {
        Ok(revert) => Json(json!({"data": revert})).into_response(),
        Err(error) => revert_error_response(error),
    }
}

async fn revert_clear_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
) -> Response {
    if !session_exists(&state, &session_id).await {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    if session_busy(&state, &session_id) {
        return revert_error_response(revert::RevertError::Busy(session_id.clone()));
    }
    match revert::clear_revert(&state, &session_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => revert_error_response(error),
    }
}

async fn revert_commit_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
) -> Response {
    if !session_exists(&state, &session_id).await {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    if session_busy(&state, &session_id) {
        return revert_error_response(revert::RevertError::Busy(session_id.clone()));
    }
    match revert::commit_revert(&state, &session_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => revert_error_response(error),
    }
}

async fn session_diff_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if !session_exists(&state, &session_id).await {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    let context = match query.get("context") {
        Some(raw) => match raw.parse::<usize>() {
            Ok(parsed) => Some(parsed),
            Err(_) => {
                return bad_request(format!("invalid `context`: {raw}")).into_response();
            }
        },
        None => None,
    };
    match revert::turn_diff(
        &state,
        &session_id,
        query.get("from").map(String::as_str),
        query.get("to").map(String::as_str),
        context,
    )
    .await
    {
        Ok(diffs) => Json(json!({
            "data": diffs.iter().map(revert::FileDiff::json).collect::<Vec<_>>()
        }))
        .into_response(),
        Err(error) => revert_error_response(error),
    }
}

/// Emits a session lifecycle event to every live surface: the run
/// broadcast (relayed into the global feed), the chat-keyed space
/// stream (idle SSE viewers), and — when no run is live to relay
/// it — the global feed directly.
fn emit_session_event(state: &ServerState, chat_id: &str, event: ServerEvent) {
    if !state.runs.emit(chat_id, event.clone()) {
        state.event_feed.publish(&event);
    }
    state.spaces.emit(chat_id, event);
}

/// Watches the config signature (providers file, provider keys,
/// agent files) and publishes upstream's `config.updated` on
/// change. Polling `revision()` also reloads config state via
/// `ensure_fresh`, mirroring upstream's reload-on-watch.
fn spawn_config_watcher(
    config: Arc<stark_config::ConfigStore>,
    feed: Arc<event_feed::EventFeed>,
    shutdown: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut revision = config.revision();
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {
                    let next = config.revision();
                    if next != revision {
                        revision = next;
                        feed.publish(&ServerEvent::new("config.updated", json!({})));
                    }
                }
            }
        }
    })
}

/// Relays service-broadcast events (permissions/forms) onto the
/// owning session's streams. `form.created` nests the session id
/// under `data.form.sessionID`; other events carry it top-level.
fn spawn_session_relay(
    state: ServerState,
    mut rx: tokio::sync::broadcast::Receiver<ServerEvent>,
    label: &'static str,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(event) => {
                    let chat_id = event
                        .data
                        .get("sessionID")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| {
                            event
                                .data
                                .get("form")
                                .and_then(|form| form.get("sessionID"))
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        })
                        .unwrap_or_default();
                    if chat_id.is_empty() {
                        tracing::warn!(
                            "{label} relay dropped event without sessionID: {}",
                            event.event
                        );
                        continue;
                    }
                    emit_session_event(&state, &chat_id, event);
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                    tracing::warn!(missed, "{label} event relay lagged; events dropped");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

/// `PATCH /api/session/:id` (upstream `session.update`): title
/// (empty string regenerates via the LLM title service), metadata,
/// permissions, archived; each applied in upstream order with its
/// durable event emitted on the chat stream.
async fn session_update_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let row = match session_row(&state, &session_id).await {
        Ok(row) => row,
        Err(response) => return response.into_response(),
    };
    if let Some(title_value) = request.get("title") {
        let Some(title) = title_value.as_str() else {
            return bad_request("title must be a string".to_string()).into_response();
        };
        if title.is_empty() {
            // Regenerate via the LLM title service (async; the
            // title updates when generation completes).
            let active = state.config.active_provider();
            let model_str = row.get("model").and_then(Value::as_str).unwrap_or_default();
            let provider_id = session_model_ref(model_str, &active)
                .and_then(|reference| reference["providerID"].as_str().map(str::to_string))
                .unwrap_or_else(|| active.clone());
            let provider = state
                .providers
                .get(&provider_id)
                .cloned()
                .unwrap_or_else(|| state.provider.clone());
            let callback_state = state.clone();
            let callback_id = session_id.clone();
            let title_handle = stark_core::spawn_title_generation(
                state.store.clone(),
                provider,
                session_id.clone(),
                false,
                Arc::new(move |new_title: &str| {
                    let callback_state = callback_state.clone();
                    let sid = callback_id.clone();
                    let owned = new_title.to_string();
                    tokio::spawn(async move {
                        emit_session_event(
                            &callback_state,
                            &sid,
                            ServerEvent::new(
                                "session.renamed",
                                json!({"sessionID": sid, "title": owned}),
                            ),
                        );
                    });
                }),
            );
            // Upstream awaits generation before later PATCH fields
            // apply (session.renamed fires during the request).
            let _ = title_handle.await;
        } else {
            let title = title.to_string();
            if let Err(error) = state.store.update_chat_title(&session_id, &title).await {
                return bad_request(error.to_string()).into_response();
            }
            emit_session_event(
                &state,
                &session_id,
                ServerEvent::new(
                    "session.renamed",
                    json!({"sessionID": session_id, "title": title}),
                ),
            );
        }
    }
    if let Some(metadata) = request.get("metadata") {
        if !metadata.is_object() {
            return bad_request("metadata must be an object".to_string()).into_response();
        }
        if let Err(error) = state.store.set_chat_metadata(&session_id, metadata).await {
            return bad_request(error.to_string()).into_response();
        }
        emit_session_event(
            &state,
            &session_id,
            ServerEvent::new(
                "session.metadata.updated",
                json!({"sessionID": session_id, "metadata": metadata}),
            ),
        );
    }
    if let Some(permissions) = request.get("permissions") {
        let valid = permissions.as_array().is_some_and(|rules| {
            rules.iter().all(|rule| {
                rule.get("action").and_then(Value::as_str).is_some()
                    && rule.get("resource").and_then(Value::as_str).is_some()
                    && matches!(
                        rule.get("effect").and_then(Value::as_str),
                        Some("allow" | "deny" | "ask")
                    )
            })
        });
        if !valid {
            return bad_request(
                "permissions must be an array of {action, resource, effect} rules".to_string(),
            )
            .into_response();
        }
        if let Err(error) = state
            .store
            .set_chat_permissions(&session_id, permissions)
            .await
        {
            return bad_request(error.to_string()).into_response();
        }
        emit_session_event(
            &state,
            &session_id,
            ServerEvent::new(
                "session.permissions",
                json!({"sessionID": session_id, "permissions": permissions}),
            ),
        );
    }
    if let Some(archived) = request.get("archived") {
        let Some(archived) = archived.as_bool() else {
            return bad_request("archived must be a boolean".to_string()).into_response();
        };
        match state.store.set_chat_archived(&session_id, archived).await {
            Ok(true) => {
                emit_session_event(
                    &state,
                    &session_id,
                    ServerEvent::new(
                        if archived {
                            "session.archived"
                        } else {
                            "session.unarchived"
                        },
                        json!({"sessionID": session_id}),
                    ),
                );
            }
            Ok(false) => {}
            Err(error) => return bad_request(error.to_string()).into_response(),
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn session_remove_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
) -> Response {
    if session_row(&state, &session_id).await.is_err() {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    // Delete the subtree (upstream deletes child sessions too).
    let chats = state.store.all_chats().await;
    let mut parents: std::collections::HashMap<String, String> = Default::default();
    for row in &chats {
        if let (Some(id), Some(parent)) = (
            row.get("id").and_then(Value::as_str),
            row.get("parentChatId")
                .or_else(|| row.get("parent_chat_id"))
                .and_then(Value::as_str),
        ) && !parent.is_empty()
        {
            parents.insert(id.to_string(), parent.to_string());
        }
    }
    let mut stack = vec![session_id.clone()];
    let mut doomed: Vec<String> = Vec::new();
    while let Some(current) = stack.pop() {
        doomed.push(current.clone());
        for (child, parent) in &parents {
            if parent == &current {
                stack.push(child.clone());
            }
        }
    }
    for id in &doomed {
        // Upstream settles pending interactions on session delete.
        state.permissions.reject_session(id).await;
        state.forms.cancel_session(id).await;
        let _ = state.store.delete_chat(id).await;
        let _ = state.store.release_blob_refs_session(id).await;
        let _ = state.store.remove_session_search(id).await;
        state.runs.forget(id);
        push_watcher::push_on_deleted(&state, id).await;
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn session_active_handler(State(state): State<ServerState>) -> Response {
    let mut data = serde_json::Map::new();
    for row in state.store.all_chats().await {
        if let Some(id) = row.get("id").and_then(Value::as_str)
            && state.runs.is_running(id)
        {
            data.insert(id.to_string(), json!({"type": "running"}));
        }
    }
    Json(json!({"data": Value::Object(data)})).into_response()
}

async fn session_fork_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let row = match session_row(&state, &session_id).await {
        Ok(row) => row,
        Err(response) => return response.into_response(),
    };
    if state.runs.is_running(&session_id) {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": "This chat is still running. Stop it before forking."})),
        )
            .into_response();
    }
    let workspace_id = row
        .get("workspace_id")
        .and_then(Value::as_str)
        .unwrap_or("ws-harness")
        .to_string();
    let workspace_path = row
        .get("workspace_path")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let before = request
        .get("before")
        .and_then(Value::as_str)
        .map(str::to_string);
    match state
        .store
        .fork_chat(
            &workspace_id,
            &workspace_path,
            &session_id,
            "",
            before.as_deref(),
        )
        .await
    {
        Ok(forked) => {
            let active_provider = state.config.active_provider();
            // fork_chat returns the new chat row (with messages).
            let mut info_row = forked.clone();
            if info_row.get("id").is_none()
                && let Some(id) = forked.get("chat_id").and_then(Value::as_str)
                && let Ok(Some(row)) = state.store.get_chat(id).await
            {
                info_row = row;
            }
            if let Some(id) = info_row.get("id").and_then(Value::as_str) {
                stark_core::plugins::admit_fork_notice(&state.store, id).await;
                let _ = state.store.sync_blob_refs_from_rollout(id).await;
            }
            Json(json!({
                "data": session_info(&state.harness_root, &info_row, None, &active_provider)
            }))
            .into_response()
        }
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

async fn session_wait_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
) -> Response {
    if session_row(&state, &session_id).await.is_err() {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    while state.runs.is_running(&session_id) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Client-facing user files from rollout image parts (upstream
/// `describe`): blob refs expose `{mime, uri, source}` without
/// bytes; inline data URLs expose `{mime, data, source}`.
fn rollout_user_files(content: &Value) -> Vec<Value> {
    let Value::Array(blocks) = content else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter_map(|block| {
            if block.get("type").and_then(Value::as_str) != Some("image") {
                return None;
            }
            let url = block.get("url").and_then(Value::as_str).unwrap_or_default();
            let mime = block
                .get("mime")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream");
            if let Some(rest) = url.strip_prefix("data:") {
                let data = rest
                    .split_once(',')
                    .map(|(_, data)| data)
                    .unwrap_or_default();
                Some(json!({"mime": mime, "data": data, "source": {"type": "inline"}}))
            } else {
                Some(json!({"mime": mime, "uri": url, "source": {"type": "inline"}}))
            }
        })
        .collect()
}

fn rollout_content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// Maps a chat rollout to upstream-shaped session messages. Tool parts
/// attach to the preceding assistant message; token records attach
/// tokens/cost there too. Simplified ToolState shapes (completed
/// {input, output}, error {input, error}) — see module divergence note.
fn map_rollout_messages(harness_root: &std::path::Path, chat_id: &str) -> Vec<Value> {
    let Some(path) = stark_store::rollout::find_rollout(harness_root, chat_id) else {
        return Vec::new();
    };
    let lines = stark_store::rollout::read_rollout(&path);
    map_rollout_messages_from_lines(&lines, chat_id)
}

fn map_rollout_messages_from_lines(
    lines: &[stark_store::rollout::RolloutLine],
    chat_id: &str,
) -> Vec<Value> {
    use stark_store::rollout::{ResponseItemPayload, RolloutItem};
    let mut outputs: std::collections::HashMap<String, (bool, String)> = Default::default();
    for line in lines {
        if let RolloutItem::ResponseItem {
            payload:
                ResponseItemPayload::FunctionCallOutput {
                    call_id,
                    output,
                    is_error,
                    ..
                },
            ..
        } = &line.item
        {
            outputs.insert(call_id.clone(), (*is_error, output.clone()));
        }
    }
    let mut messages: Vec<Value> = Vec::new();
    let mut last_assistant: Option<usize> = None;
    // Resolved agent in effect at each assistant message (upstream
    // stamps `agent` on every Assistant at step start).
    let mut current_agent: Option<String> = None;
    // Index of a running compaction message awaiting its terminal
    // update (upstream updates the same message in place).
    let mut pending_compaction: Option<usize> = None;
    // Shell messages by shell id awaiting their ended update.
    let mut pending_shells: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for (index, line) in lines.iter().enumerate() {
        let created = chrono::DateTime::parse_from_rfc3339(&line.timestamp)
            .map(|parsed| parsed.timestamp_millis())
            .unwrap_or(0);
        let ordinal = line.ordinal.unwrap_or(index as u64 + 1);
        let message_id = |payload_id: &Option<String>| {
            payload_id.clone().unwrap_or_else(|| format!("m{ordinal}"))
        };
        match &line.item {
            RolloutItem::ResponseItem {
                payload:
                    ResponseItemPayload::Message {
                        id,
                        role,
                        content,
                        provider,
                        model,
                        ..
                    },
                metadata,
            } => {
                let mut base = json!({
                    "id": message_id(id),
                    "sessionID": chat_id,
                    "time": {"created": created},
                });
                if let Some(meta) = metadata
                    && meta.as_object().is_some_and(|object| !object.is_empty())
                {
                    base["metadata"] = json!(meta);
                }
                match role.as_str() {
                    "user" => {
                        let mut message = base;
                        message["type"] = json!("user");
                        message["text"] = json!(rollout_content_text(content));
                        message["files"] = json!(rollout_user_files(content));
                        messages.push(message);
                        last_assistant = None;
                    }
                    "assistant" => {
                        let mut message = base;
                        message["type"] = json!("assistant");
                        if let Some(agent) = &current_agent {
                            message["agent"] = json!(agent);
                        }
                        if let (Some(provider), Some(model)) = (provider, model) {
                            message["model"] =
                                session_model_ref(&format!("{provider}/{model}"), provider)
                                    .unwrap_or(Value::Null);
                        }
                        message["cost"] = json!(0f64);
                        let text = rollout_content_text(content);
                        message["content"] = if text.is_empty() {
                            json!([])
                        } else {
                            json!([{"type": "text", "text": text}])
                        };
                        messages.push(message);
                        last_assistant = Some(messages.len() - 1);
                    }
                    "system" => {
                        let mut message = base;
                        message["type"] = json!("system");
                        message["text"] = json!(rollout_content_text(content));
                        // Instruction-update notices carry upstream's
                        // description + metadata (notice/sources/delta).
                        if let Some(meta) = metadata
                            && meta.get("notice").and_then(Value::as_str) == Some("instructions")
                        {
                            if let Some(sources) =
                                meta.get("instructionSources").and_then(Value::as_array)
                            {
                                let joined = sources
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                message["description"] =
                                    json!(format!("Instructions updated: {joined}"));
                            }
                            message["metadata"] = json!(meta);
                        }
                        messages.push(message);
                        last_assistant = None;
                    }
                    _ => {}
                }
            }
            RolloutItem::ResponseItem {
                payload: ResponseItemPayload::Reasoning { summary, .. },
                ..
            } => {
                let text = summary
                    .iter()
                    .map(|part| part.text.as_str())
                    .collect::<Vec<_>>()
                    .join("");
                if !text.is_empty() {
                    let part =
                        json!({"type": "reasoning", "text": text, "time": {"created": created}});
                    match last_assistant {
                        Some(idx) => {
                            if let Some(content) = messages[idx]["content"].as_array_mut() {
                                content.push(part);
                            }
                        }
                        None => {
                            let mut message = json!({
                                "id": format!("m{ordinal}"),
                                "sessionID": chat_id,
                                "type": "assistant",
                                "time": {"created": created},
                                "cost": 0f64,
                                "content": [part],
                            });
                            if let Some(agent) = &current_agent {
                                message["agent"] = json!(agent);
                            }
                            messages.push(std::mem::take(&mut message));
                            last_assistant = Some(messages.len() - 1);
                        }
                    }
                }
            }
            RolloutItem::ResponseItem {
                payload:
                    ResponseItemPayload::FunctionCall {
                        call_id,
                        name,
                        arguments,
                        ..
                    },
                ..
            } => {
                let input: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
                let state = match outputs.get(call_id) {
                    Some((false, output)) => {
                        json!({"status": "completed", "input": input, "output": output})
                    }
                    Some((true, output)) => {
                        json!({"status": "error", "input": input, "error": output})
                    }
                    None => json!({"status": "running", "input": input}),
                };
                let part = json!({
                    "type": "tool",
                    "id": call_id,
                    "name": name,
                    "state": state,
                    "time": {"created": created},
                });
                match last_assistant {
                    Some(idx) => {
                        if let Some(content) = messages[idx]["content"].as_array_mut() {
                            content.push(part);
                        }
                    }
                    None => {
                        let mut message = json!({
                            "id": format!("m{ordinal}"),
                            "sessionID": chat_id,
                            "type": "assistant",
                            "time": {"created": created},
                            "cost": 0f64,
                            "content": [part],
                        });
                        if let Some(agent) = &current_agent {
                            message["agent"] = json!(agent);
                        }
                        messages.push(std::mem::take(&mut message));
                        last_assistant = Some(messages.len() - 1);
                    }
                }
            }
            RolloutItem::TokenUsageRecord { payload } => {
                // Generate-sourced usage folds into session totals
                // only (upstream UsageRecorded attributes to the
                // session row); never onto a preceding assistant.
                if payload.source.as_deref() == Some("generate") {
                    // totals-only record: skip message attach
                } else if let Some(idx) = last_assistant {
                    let message = &mut messages[idx];
                    message["tokens"] = json!({
                        "input": payload.input_tokens,
                        "output": payload.output_tokens,
                        "reasoning": payload.reasoning_tokens.unwrap_or(0),
                        "cache": {"read": payload.cached_tokens.unwrap_or(0), "write": 0},
                    });
                    message["cost"] = json!(payload.cost.unwrap_or(0.0));
                }
            }
            RolloutItem::Compacted { payload } => {
                // Status is a closed upstream union; unknown stored
                // values normalize to completed.
                let status = match payload.status.as_str() {
                    "running" => "running",
                    "failed" => "failed",
                    _ => "completed",
                };
                let message_id = payload
                    .input_id
                    .clone()
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| format!("m{ordinal}"));
                let mut message = json!({
                    "id": message_id,
                    "sessionID": chat_id,
                    "type": "compaction",
                    "status": status,
                    "reason": payload.reason,
                    "time": {"created": created},
                });
                match status {
                    "running" => {
                        message["summary"] = json!("");
                    }
                    "failed" => {
                        if let Some(error) = &payload.error {
                            message["error"] =
                                json!(stark_store::rollout::session_error_value(error));
                        }
                    }
                    _ => {
                        message["summary"] = json!(payload.summary);
                        if let Some(model) = payload
                            .model
                            .as_deref()
                            .filter(|value| !value.is_empty())
                            .and_then(|value| session_model_ref(value, ""))
                            .filter(|reference| {
                                reference["providerID"]
                                    .as_str()
                                    .is_some_and(|provider| !provider.is_empty())
                            })
                        {
                            message["model"] = model;
                        }
                        if let Some(metadata) = &payload.metadata {
                            message["metadata"] = json!(metadata);
                        }
                        // Upstream compaction messages carry the kept
                        // tail reference in metadata (`keepID`); the
                        // recent text itself is rebuilt on load.
                        if let Some(keep_id) =
                            payload.keep_id.as_deref().filter(|value| !value.is_empty())
                        {
                            if !message["metadata"].is_object() {
                                message["metadata"] = json!({});
                            }
                            message["metadata"]["keepID"] = json!(keep_id);
                        }
                        if let Some(native) = &payload.native {
                            message["native"] = json!(native);
                        }
                        if let Some(credential_id) = &payload.credential_id {
                            message["credentialID"] = json!(credential_id);
                        }
                        if let Some(cost) = payload.cost {
                            message["cost"] = json!(cost);
                        }
                    }
                }
                if status != "running"
                    && (payload.input_tokens.is_some()
                        || payload.output_tokens.is_some()
                        || payload.reasoning_tokens.is_some()
                        || payload.cache_read_tokens.is_some()
                        || payload.cache_write_tokens.is_some())
                {
                    message["tokens"] = json!({
                        "input": payload.input_tokens.unwrap_or(0),
                        "output": payload.output_tokens.unwrap_or(0),
                        "reasoning": payload.reasoning_tokens.unwrap_or(0),
                        "cache": {
                            "read": payload.cache_read_tokens.unwrap_or(0),
                            "write": payload.cache_write_tokens.unwrap_or(0),
                        },
                    });
                }
                let terminal = status == "completed" || status == "failed";
                if terminal && let Some(index) = pending_compaction.take() {
                    // Upstream updates the running message in place:
                    // preserve its id and creation time. Metadata:
                    // completed merges running under terminal; failed
                    // keeps the running metadata when present.
                    let id = messages[index]["id"].clone();
                    let running_created = messages[index]["time"]["created"].clone();
                    let running_metadata = messages[index].get("metadata").cloned();
                    let merged_metadata = match (running_metadata, message.get("metadata").cloned())
                    {
                        (Some(mut running), Some(terminal_meta)) => {
                            if let (Some(running_obj), Some(terminal_obj)) =
                                (running.as_object_mut(), terminal_meta.as_object())
                            {
                                for (key, value) in terminal_obj {
                                    running_obj.insert(key.clone(), value.clone());
                                }
                            }
                            Some(running)
                        }
                        (running, terminal_meta) => {
                            if status == "failed" {
                                running.or(terminal_meta)
                            } else {
                                terminal_meta.or(running)
                            }
                        }
                    };
                    message["id"] = id;
                    message["time"] = json!({"created": running_created});
                    match merged_metadata {
                        Some(metadata) => message["metadata"] = metadata,
                        None => {
                            let _ = message
                                .as_object_mut()
                                .map(|object| object.remove("metadata"));
                        }
                    }
                    messages[index] = message;
                } else {
                    messages.push(message);
                    if status == "running" {
                        pending_compaction = Some(messages.len() - 1);
                    }
                }
                last_assistant = None;
            }
            RolloutItem::EventMsg {
                payload:
                    stark_store::rollout::EventMsgPayload::ShellStarted {
                        shell_id,
                        command,
                        status,
                        metadata,
                        info: _,
                    },
            } => {
                let mut message = json!({
                    "id": format!("m{ordinal}"),
                    "sessionID": chat_id,
                    "type": "shell",
                    "shellID": shell_id,
                    "command": command,
                    "status": status,
                    "time": {"created": created},
                });
                if let Some(metadata) = metadata
                    && metadata
                        .as_object()
                        .is_some_and(|object| !object.is_empty())
                {
                    message["metadata"] = json!(metadata);
                }
                messages.push(message);
                pending_shells.insert(shell_id.clone(), messages.len() - 1);
                last_assistant = None;
            }
            RolloutItem::EventMsg {
                payload:
                    stark_store::rollout::EventMsgPayload::ShellEnded {
                        shell_id,
                        status,
                        exit,
                        output,
                        truncated,
                        output_cursor,
                        output_size,
                        ..
                    },
            } => {
                // Upstream updates the shell message in place
                // (re-applying a duplicate ended is harmless);
                // an ended without a started is dropped.
                if let Some(index) = pending_shells.get(shell_id).copied() {
                    let message = &mut messages[index];
                    message["status"] = json!(status);
                    match exit {
                        Some(exit) => message["exit"] = json!(exit),
                        None => {
                            let _ = message.as_object_mut().map(|object| object.remove("exit"));
                        }
                    }
                    if let Some(output) = output {
                        let size = output_size.unwrap_or(output.len() as i64);
                        message["output"] = json!({
                            "output": output,
                            "cursor": output_cursor.unwrap_or(size),
                            "size": size,
                            "truncated": truncated,
                        });
                    }
                    message["time"] = json!({
                        "created": message["time"]["created"].clone(),
                        "completed": created,
                    });
                }
                last_assistant = None;
            }
            RolloutItem::EventMsg {
                payload: stark_store::rollout::EventMsgPayload::AgentSwitched { agent, previous },
            } => {
                let mut message = json!({
                    "id": format!("m{ordinal}"),
                    "sessionID": chat_id,
                    "type": "agent-switched",
                    "time": {"created": created},
                    "agent": agent,
                });
                if let Some(previous) = previous {
                    message["previous"] = json!(previous);
                }
                current_agent = Some(agent.clone());
                messages.push(message);
                last_assistant = None;
            }
            RolloutItem::EventMsg {
                payload: stark_store::rollout::EventMsgPayload::AgentContext { agent_key, .. },
            } => {
                current_agent = Some(agent_key.clone());
            }
            RolloutItem::EventMsg {
                payload: stark_store::rollout::EventMsgPayload::ModelSwitched { model, previous },
            } => {
                let mut message = json!({
                    "id": format!("m{ordinal}"),
                    "sessionID": chat_id,
                    "type": "model-switched",
                    "time": {"created": created},
                    "model": session_model_ref(model, "").unwrap_or(Value::Null),
                });
                if let Some(previous) = previous {
                    message["previous"] =
                        json!(session_model_ref(previous, "").unwrap_or(Value::Null));
                }
                messages.push(message);
                last_assistant = None;
            }
            RolloutItem::EventMsg {
                payload:
                    stark_store::rollout::EventMsgPayload::LocationSwitched {
                        directory,
                        project_id,
                        previous_directory,
                        previous_project_id,
                    },
            } => {
                let mut message = json!({
                    "id": format!("m{ordinal}"),
                    "sessionID": chat_id,
                    "type": "location-switched",
                    "location": {"directory": directory},
                    "time": {"created": created},
                });
                if let Some(project_id) = project_id {
                    message["projectID"] = json!(project_id);
                }
                if previous_directory.is_some() || previous_project_id.is_some() {
                    let mut previous = json!({});
                    if let Some(previous_directory) = previous_directory {
                        previous["location"] = json!({"directory": previous_directory});
                    }
                    if let Some(previous_project_id) = previous_project_id {
                        previous["projectID"] = json!(previous_project_id);
                    }
                    message["previous"] = previous;
                }
                messages.push(message);
                last_assistant = None;
            }
            RolloutItem::EventMsg {
                payload:
                    stark_store::rollout::EventMsgPayload::Synthetic {
                        text,
                        description,
                        metadata,
                    },
            } => {
                let mut message = json!({
                    "id": format!("m{ordinal}"),
                    "sessionID": chat_id,
                    "type": "synthetic",
                    "text": text,
                    "time": {"created": created},
                });
                if let Some(description) = description {
                    message["description"] = json!(description);
                }
                if let Some(metadata) = metadata {
                    message["metadata"] = json!(metadata);
                }
                messages.push(message);
                last_assistant = None;
            }
            RolloutItem::EventMsg {
                payload: stark_store::rollout::EventMsgPayload::Skill { skill, name, text },
            } => {
                messages.push(json!({
                    "id": format!("m{ordinal}"),
                    "sessionID": chat_id,
                    "type": "skill",
                    "skill": skill,
                    "name": name,
                    "text": text,
                    "time": {"created": created},
                }));
                last_assistant = None;
            }
            RolloutItem::EventMsg {
                payload: stark_store::rollout::EventMsgPayload::Idle { outcome, error },
            } => {
                // Upstream settleAssistant targets the latest
                // incomplete assistant regardless of intervening
                // records; Stark failed turns record an Error event
                // between assistant and idle, so a pointer-based
                // settle would never fire there.
                let assistant = messages.iter_mut().rev().find(|message| {
                    message["type"] == "assistant" && message["time"]["completed"].is_null()
                });
                if let Some(assistant) = assistant {
                    assistant["time"]["completed"] = json!(created);
                    match outcome {
                        stark_store::rollout::IdleOutcome::Succeeded => {}
                        stark_store::rollout::IdleOutcome::Failed => {
                            assistant["finish"] = json!("error");
                            if let Some(error) = error {
                                assistant["error"] =
                                    json!(stark_store::rollout::session_error_value(error));
                            }
                        }
                        stark_store::rollout::IdleOutcome::Interrupted => {
                            assistant["finish"] = json!("error");
                            assistant["error"] = json!(error.as_ref().map_or_else(
                                || json!({"type": "aborted", "message": "Step interrupted"}),
                                |error| stark_store::rollout::session_error_value(error),
                            ));
                        }
                    }
                }
                let mut message = json!({
                    "id": format!("m{ordinal}"),
                    "sessionID": chat_id,
                    "type": "idle",
                    "outcome": outcome.as_str(),
                    "time": {"created": created},
                });
                if let Some(error) = error {
                    message["error"] = json!(stark_store::rollout::session_error_value(error));
                }
                messages.push(message);
                last_assistant = None;
            }
            RolloutItem::EventMsg {
                payload: stark_store::rollout::EventMsgPayload::Error { message, .. },
            } => {
                messages.push(json!({
                    "id": format!("m{ordinal}"),
                    "sessionID": chat_id,
                    "type": "system",
                    "time": {"created": created},
                    "text": message,
                }));
                last_assistant = None;
            }
            _ => {}
        }
    }
    messages
}

#[derive(Debug, Deserialize, Default)]
struct SessionMessagesQuery {
    #[serde(default)]
    limit: Option<u64>,
    #[serde(default)]
    order: Option<String>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(rename = "type", default)]
    message_type: Option<String>,
}

type SessionPage = (Vec<Value>, Option<String>, Option<String>);

fn session_messages_page(
    messages: &[Value],
    query: &SessionMessagesQuery,
) -> Result<SessionPage, String> {
    let order = query.order.as_deref().unwrap_or("desc");
    if !matches!(order, "asc" | "desc") {
        return Err("invalid order".to_string());
    }
    let limit = query.limit.unwrap_or(50);
    if limit == 0 || limit > 200 {
        return Err("limit must be between 1 and 200".to_string());
    }
    let limit = limit as usize;
    let mut ordered: Vec<&Value> = messages.iter().collect();
    if order == "desc" {
        ordered.reverse();
    }
    if let Some(message_type) = &query.message_type {
        ordered.retain(|message| {
            message.get("type").and_then(Value::as_str) == Some(message_type.as_str())
        });
    }
    let (start, end) = match &query.cursor {
        Some(cursor) => {
            let bytes = hex_decode(cursor).ok_or_else(|| "invalid cursor".to_string())?;
            let value: Value =
                serde_json::from_slice(&bytes).map_err(|_| "invalid cursor".to_string())?;
            let anchor_id = value
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| "invalid cursor".to_string())?
                .to_string();
            let dir = value
                .get("dir")
                .and_then(Value::as_str)
                .unwrap_or("next")
                .to_string();
            let index = ordered
                .iter()
                .position(|message| {
                    message.get("id").and_then(Value::as_str) == Some(anchor_id.as_str())
                })
                .ok_or_else(|| "invalid cursor".to_string())?;
            if dir == "prev" {
                (index.saturating_sub(limit), index)
            } else {
                (index + 1, (index + 1 + limit).min(ordered.len()))
            }
        }
        None => (0, limit.min(ordered.len())),
    };
    let page: Vec<Value> = ordered[start..end]
        .iter()
        .map(|message| (*message).clone())
        .collect();
    let previous = (start > 0).then(|| {
        session_cursor_encode(
            ordered[start]["id"].as_str().unwrap_or_default(),
            "prev",
            order,
        )
    });
    let next = (end < ordered.len()).then(|| {
        session_cursor_encode(
            ordered[end - 1]["id"].as_str().unwrap_or_default(),
            "next",
            order,
        )
    });
    Ok((page, previous, next))
}

async fn session_messages_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Query(query): Query<SessionMessagesQuery>,
) -> Response {
    if session_row(&state, &session_id).await.is_err() {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    let messages = map_rollout_messages(&state.harness_root, &session_id);
    match session_messages_page(&messages, &query) {
        Ok((page, previous, next)) => {
            let mut cursor = json!({});
            if let Some(previous) = previous {
                cursor["previous"] = json!(previous);
            }
            if let Some(next) = next {
                cursor["next"] = json!(next);
            }
            Json(json!({"data": page, "cursor": cursor})).into_response()
        }
        Err(error) => bad_request(error).into_response(),
    }
}

async fn session_message_get_handler(
    State(state): State<ServerState>,
    Path((session_id, message_id)): Path<(String, String)>,
) -> Response {
    if session_row(&state, &session_id).await.is_err() {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    let messages = map_rollout_messages(&state.harness_root, &session_id);
    match messages
        .iter()
        .find(|message| message.get("id").and_then(Value::as_str) == Some(message_id.as_str()))
    {
        Some(message) => Json(json!({"data": message})).into_response(),
        None => not_found(format!("message not found: {message_id}")).into_response(),
    }
}

/// Rebuilt recent text for `session.context`, via the core
/// history loader (upstream `SessionHistory.load(.., "latest")`
/// and its `withRecentText` rebuild). Present only when the
/// loader actually rebuilt it (valid `keepID`); otherwise
/// upstream leaves the compaction message unchanged.
fn session_context_recent(
    lines: &[stark_store::rollout::RolloutLine],
    epoch: Option<i64>,
) -> Option<String> {
    let all = stark_core::history::entries_from_rollout(lines);
    let entries =
        stark_core::history::load_entries_from(&all, &stark_core::history::Boundary::Latest, epoch);
    entries
        .first()
        .and_then(|entry| entry.compaction())
        .filter(|compaction| compaction.status == "completed")
        .and_then(|compaction| compaction.recent.clone())
}

/// Slices projected messages to the active context (upstream
/// `Session.context`): from the latest completed compaction on,
/// recent text rebuilt into its metadata, system messages before
/// a native compaction and superseded instruction notices dropped.
fn session_context_slice(
    messages: Vec<Value>,
    recent: Option<String>,
    epoch: Option<i64>,
    seq_by_id: &std::collections::HashMap<String, i64>,
) -> Vec<Value> {
    let start = messages
        .iter()
        .rposition(|message| {
            message.get("type").and_then(Value::as_str) == Some("compaction")
                && message.get("status").and_then(Value::as_str) == Some("completed")
        })
        .unwrap_or(0);
    let mut slice: Vec<Value> = messages.into_iter().skip(start).collect();
    if let Some(recent) = recent
        && let Some(first) = slice.first_mut()
        && first.get("type").and_then(Value::as_str) == Some("compaction")
        && first.get("status").and_then(Value::as_str) == Some("completed")
    {
        if !first["metadata"].is_object() {
            first["metadata"] = json!({});
        }
        first["metadata"]["recent"] = json!(recent);
    }
    let native_index = slice.iter().rposition(|message| {
        message.get("type").and_then(Value::as_str) == Some("compaction")
            && message.get("native").is_some()
    });
    let epoch = epoch.unwrap_or(i64::MAX);
    slice
        .into_iter()
        .enumerate()
        .filter(|(index, message)| {
            if message.get("type").and_then(Value::as_str) != Some("system") {
                return true;
            }
            if native_index.is_some_and(|native| *index < native) {
                return false;
            }
            if message["metadata"]["notice"].as_str() == Some("instructions") {
                // Resolve seq from the line-derived id map first
                // (imported payload ids), falling back to the
                // canonical `m{seq}` wire id form.
                let seq = message.get("id").and_then(Value::as_str).and_then(|id| {
                    seq_by_id
                        .get(id)
                        .copied()
                        .or_else(|| stark_core::history::parse_entry_seq(id))
                });
                if seq.is_some_and(|seq| seq < epoch) {
                    return false;
                }
            }
            true
        })
        .map(|(_, message)| message)
        .collect()
}

/// Session row with the tagged upstream `SessionNotFoundError`
/// shape (canonical routes: context/generate).
async fn tagged_session_row(state: &ServerState, session_id: &str) -> Result<Value, Box<Response>> {
    match state.store.get_chat(session_id).await {
        Ok(Some(row)) => Ok(row),
        Ok(None) => Err(Box::new(
            (
                StatusCode::NOT_FOUND,
                Json(json!({
                    "_tag": "SessionNotFoundError",
                    "sessionID": session_id,
                    "message": format!("Session not found: {session_id}"),
                })),
            )
                .into_response(),
        )),
        Err(error) => Err(Box::new(bad_request(error.to_string()).into_response())),
    }
}

/// `GET /api/session/:sessionID/context` (upstream
/// `session.context`): the active context messages (all messages
/// from the latest completed compaction on).
async fn session_context_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(response) = tagged_session_row(&state, &session_id).await {
        return *response;
    }
    let epoch = match state.store.instruction_epoch_start(&session_id).await {
        Ok(epoch) => epoch,
        Err(error) => return bad_request(error.to_string()).into_response(),
    };
    // Single rollout read shared by projection and recent rebuild.
    let lines = stark_store::rollout::find_rollout(&state.harness_root, &session_id)
        .map(|path| stark_store::rollout::read_rollout(&path))
        .unwrap_or_default();
    let messages = map_rollout_messages_from_lines(&lines, &session_id);
    let recent = session_context_recent(&lines, epoch);
    // Payload-id → rollout ordinal, for imported transcripts whose
    // message ids are not the canonical `m{seq}` form.
    let mut seq_by_id: std::collections::HashMap<String, i64> = Default::default();
    for (index, line) in lines.iter().enumerate() {
        if let stark_store::rollout::RolloutItem::ResponseItem {
            payload: stark_store::rollout::ResponseItemPayload::Message { id: Some(id), .. },
            ..
        } = &line.item
        {
            let seq = line.ordinal.unwrap_or(index as u64 + 1) as i64;
            seq_by_id.insert(id.clone(), seq);
        }
    }
    let data = session_context_slice(messages, recent, epoch, &seq_by_id);
    Json(json!({"data": data})).into_response()
}

fn session_generate_unavailable(message: String) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "_tag": "ServiceUnavailableError",
            "message": message,
            "service": "session generation",
        })),
    )
        .into_response()
}

/// `POST /api/session/:sessionID/generate` (upstream
/// `session.generate`): transient text generation from the
/// session's settled context. History is not mutated; the call's
/// usage is recorded to the rollout (upstream publishes the
/// internal `session.usage.recorded` event feeding session stats).
async fn session_generate_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    // Upstream decodes the payload before resolving the session.
    let Some(prompt) = request.get("prompt").and_then(Value::as_str) else {
        return bad_request("prompt must be a string".to_string()).into_response();
    };
    let prompt = prompt.to_string();
    let row = match tagged_session_row(&state, &session_id).await {
        Ok(row) => row,
        Err(response) => return *response,
    };
    let workspace = row
        .get("workspacePath")
        .or_else(|| row.get("workspace_path"))
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| state.harness_root.clone());
    let workspace_id = state
        .store
        .workspace_id_for_path(&workspace.to_string_lossy());
    let active = state.config.active_provider();
    let model_str = row
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let model_ref_json = session_model_ref(&model_str, &active);
    let provider_id = model_ref_json
        .as_ref()
        .and_then(|reference| reference["providerID"].as_str())
        .unwrap_or(active.as_str())
        .to_string();
    let model_id = model_ref_json
        .as_ref()
        .and_then(|reference| reference["id"].as_str())
        .unwrap_or("")
        .to_string();
    let variant = model_ref_json
        .as_ref()
        .and_then(|reference| reference["variant"].as_str())
        .map(str::to_string);
    let Some(base_provider) = state.providers.get(&provider_id).cloned() else {
        return session_generate_unavailable(format!("unknown provider '{provider_id}'"));
    };
    let provider = if model_id.is_empty() {
        base_provider
    } else {
        match base_provider.with_model(&model_id) {
            Ok(provider) => provider,
            Err(error) => return session_generate_unavailable(error.to_string()),
        }
    };

    // Settled history (upstream `SessionHistory.preview` with the
    // model boundary): Stark entries carry no completion marker,
    // so a trailing assistant with unresolved calls (or no content
    // at all) is treated as the unsettled tail; a completed final
    // reply is kept.
    let epoch = match state.store.instruction_epoch_start(&session_id).await {
        Ok(epoch) => epoch,
        Err(error) => return bad_request(error.to_string()).into_response(),
    };
    let lines = stark_store::rollout::find_rollout(&state.harness_root, &session_id)
        .map(|path| stark_store::rollout::read_rollout(&path))
        .unwrap_or_default();
    let all = stark_core::history::entries_from_rollout(&lines);
    let boundary_model = stark_core::history::ModelRef {
        provider_id: provider_id.clone(),
        id: model_id.clone(),
        variant,
    };
    let mut entries = stark_core::history::load_entries_from(
        &all,
        &stark_core::history::Boundary::Model(boundary_model),
        epoch,
    );
    stark_core::history::hydrate_entry_images(&state.store, &mut entries).await;
    let unsettled_tail = matches!(
        entries.last().map(|entry| &entry.kind),
        Some(stark_core::history::EntryKind::Assistant {
            text,
            calls,
            ..
        }) if calls.iter().any(|call| call.output.is_none())
            || (calls.is_empty() && text.is_empty())
    );
    if unsettled_tail {
        entries.pop();
    }

    // System prompt via the same preview assembly the agent config
    // preview uses (agent part + instruction text); an unresolvable
    // agent degrades to no system part instead of failing.
    let scope = row
        .get("agentKey")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())
        .unwrap_or("agent")
        .to_string();
    let system = {
        let registry = agent_registry(&state);
        let canonical = registry
            .canonical_key(&scope)
            .unwrap_or_else(|| scope.clone());
        let file = state
            .config
            .agent(&canonical)
            .or_else(|| builtin_spec(&canonical).map(|_| AgentFile::default()));
        match file
            .as_ref()
            .map(|file| resolve_definition(&state.config, &state.harness_root, &canonical, file))
        {
            Some(Ok(effective)) => {
                preview_system_prompt(
                    &effective,
                    &workspace,
                    &workspace_id,
                    &state.harness_root,
                    "build",
                )
                .await
            }
            Some(Err(error)) => {
                tracing::warn!(
                    "session generate: agent '{canonical}' failed to resolve for {session_id}: {error}"
                );
                String::new()
            }
            None => {
                tracing::warn!(
                    "session generate: unknown agent '{canonical}' for {session_id}; no system prompt"
                );
                String::new()
            }
        }
    };

    let mut messages: Vec<ChatMessage> = Vec::new();
    if !system.trim().is_empty() {
        messages.push(ChatMessage::system(system));
    }
    messages.extend(stark_core::history::to_llm_messages(&entries));
    messages.push(ChatMessage::user(prompt));
    let session = ProviderSession {
        session_id: &session_id,
        affinity: &session_id,
        reasoning_effort: None,
        max_tokens: None,
        text_verbosity: None,
    };
    let completion = match provider
        .complete_text_for_session(&messages, 0.0, session)
        .await
    {
        Ok(completion) => completion,
        Err(error) => return session_generate_unavailable(error.to_string()),
    };
    let usage = completion.usage;
    let cached = usage.cached_tokens.min(usage.input_tokens);
    let miss = usage.input_tokens.saturating_sub(cached);
    let pricing = stark_providers::pricing_for(&model_str);
    let cost = if usage.cost > 0.0 {
        usage.cost
    } else {
        pricing.cost(&usage)
    };
    // Record usage like a run step (upstream `UsageRecorded` ->
    // projector stats), tagged as generate-sourced so projection
    // folds it into totals only, never onto a preceding assistant.
    // History itself is untouched.
    let usage_item = stark_store::rollout::RolloutItem::TokenUsageRecord {
        payload: stark_store::rollout::TokenUsagePayload {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cached_tokens: Some(cached),
            reasoning_tokens: Some(usage.reasoning_tokens),
            total_tokens: Some(usage.total_tokens),
            cost: Some(cost),
            source: Some("generate".to_string()),
        },
    };
    match stark_store::rollout::RolloutWriter::open(
        &state.harness_root,
        &session_id,
        &workspace_id,
        &workspace,
        &model_str,
    )
    .await
    {
        Ok(mut writer) => {
            stark_core::record_usage_with_source(
                &state.store,
                &mut writer,
                &session_id,
                usage.input_tokens,
                usage.output_tokens,
                Some(cached),
                Some(usage.reasoning_tokens),
                Some(usage.total_tokens),
                Some(cost),
                Some("generate"),
            )
            .await;
        }
        Err(stark_store::StoreError::Locked(_)) => {
            // A live run holds the writer: append unlocked like the
            // agent/model switch records (tail repair + rescan).
            match stark_store::rollout::append_rollout_item_unlocked(
                &state.harness_root,
                &session_id,
                usage_item,
            )
            .await
            {
                Ok(ordinal) => {
                    if let Some(path) =
                        stark_store::rollout::find_rollout(&state.harness_root, &session_id)
                    {
                        let relative = path
                            .strip_prefix(&state.harness_root)
                            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                            .unwrap_or_else(|_| path.to_string_lossy().to_string());
                        let _ = state
                            .store
                            .record_rollout(&session_id, &relative, ordinal as i64, None)
                            .await;
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        "session generate usage record failed for {session_id}: {error}"
                    );
                }
            }
        }
        Err(error) => {
            tracing::warn!("session generate usage record failed for {session_id}: {error}");
        }
    }
    Json(json!({
        "data": {
            "text": completion.text,
            "tokens": {
                "input": miss,
                // Upstream reports visible output (excludes reasoning).
                "output": usage
                    .output_tokens
                    .saturating_sub(usage.reasoning_tokens),
                "reasoning": usage.reasoning_tokens,
                "cache": {"read": cached, "write": 0},
            },
            "cost": cost,
        }
    }))
    .into_response()
}

fn session_sanitize(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                if matches!(
                    key.as_str(),
                    "text" | "title" | "directory" | "output" | "error" | "summary"
                ) && child.is_string()
                {
                    *child = Value::String(String::new());
                } else {
                    session_sanitize(child);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                session_sanitize(item);
            }
        }
        _ => {}
    }
}

#[derive(Debug, Deserialize, Default)]
struct SessionExportQuery {
    #[serde(default)]
    sanitize: Option<String>,
}

async fn session_export_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Query(query): Query<SessionExportQuery>,
) -> Response {
    let row = match session_row(&state, &session_id).await {
        Ok(row) => row,
        Err(response) => return response.into_response(),
    };
    let active_provider = state.config.active_provider();
    let role = row
        .get("agent_key")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut transfer = json!({
        "info": session_info(&state.harness_root, &row, role.as_deref(), &active_provider),
        "messages": map_rollout_messages(&state.harness_root, &session_id),
    });
    if query.sanitize.as_deref() == Some("true") {
        session_sanitize(&mut transfer);
    }
    Json(json!({"data": transfer})).into_response()
}

/// Parses an upstream `SessionError` object into the stored
/// payload, defaulting a missing `type` to `unknown` (never
/// dropping the whole error).
fn parse_imported_session_error(
    error: &Value,
) -> Box<stark_store::rollout::CompactionErrorPayload> {
    Box::new(stark_store::rollout::CompactionErrorPayload {
        ty: error
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
        message: error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        status: error
            .get("status")
            .and_then(Value::as_u64)
            .filter(|status| (100..=599).contains(status))
            .map(|status| status as u16),
        response_body: error
            .get("response")
            .and_then(|response| response.get("body"))
            .and_then(Value::as_str)
            .map(str::to_string),
        retry_after_ms: error.get("retryAfterMs").and_then(Value::as_u64),
    })
}

async fn session_import_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    use stark_store::rollout::{ReasoningSummary, ResponseItemPayload, RolloutItem};
    let info = request.get("info").cloned().unwrap_or(Value::Null);
    let Some(session_id) = info.get("id").and_then(Value::as_str).map(str::to_string) else {
        return bad_request("import requires info.id".to_string()).into_response();
    };
    if state
        .store
        .get_chat(&session_id)
        .await
        .ok()
        .flatten()
        .is_some()
    {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": format!("Session already exists: {session_id}"),
                "resource": session_id,
            })),
        )
            .into_response();
    }
    let parent_id = info
        .get("parentID")
        .and_then(Value::as_str)
        .map(str::to_string);
    let parent_row = match &parent_id {
        Some(parent_id) => match state.store.get_chat(parent_id).await {
            Ok(Some(row)) => Some(row),
            _ => {
                return not_found(format!("session not found: {parent_id}")).into_response();
            }
        },
        None => None,
    };
    let location = request.get("location").cloned().unwrap_or(Value::Null);
    let directory = location
        .get("directory")
        .and_then(Value::as_str)
        .or_else(|| {
            info.get("location")
                .and_then(|loc| loc.get("directory"))
                .and_then(Value::as_str)
        })
        .map(PathBuf::from)
        .unwrap_or_else(|| state.harness_root.clone());
    let location_workspace = location
        .get("workspaceID")
        .and_then(Value::as_str)
        .or_else(|| info.get("projectID").and_then(Value::as_str));
    let (workspace_id, workspace_path) = match &parent_row {
        Some(parent) => (
            parent
                .get("workspace_id")
                .and_then(Value::as_str)
                .unwrap_or("ws-harness")
                .to_string(),
            PathBuf::from(
                parent
                    .get("workspace_path")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ),
        ),
        None => session_resolve_workspace(&state, &directory, location_workspace),
    };
    let model = session_model_string(info.get("model"));
    let title = info
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Imported session")
        .to_string();
    if let Err(error) = state
        .store
        .ensure_chat(
            &session_id,
            &workspace_id,
            &workspace_path.to_string_lossy(),
            &model,
            &title,
        )
        .await
    {
        return bad_request(error.to_string()).into_response();
    }
    if let (Some(parent_id), Some(parent)) = (&parent_id, &parent_row) {
        let parent_workspace = parent
            .get("workspace_id")
            .and_then(Value::as_str)
            .unwrap_or("ws-harness");
        let _ = state
            .store
            .set_parent_chat(&session_id, parent_id, parent_workspace)
            .await;
    }
    if let Some(agent) = info.get("agent").and_then(Value::as_str) {
        let _ = state.store.set_chat_agent(&session_id, agent).await;
    }

    // Project messages into the canonical rollout.
    let messages = request
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut writer = match stark_store::rollout::RolloutWriter::open(
        &state.harness_root,
        &session_id,
        &workspace_id,
        &workspace_path,
        &model,
    )
    .await
    {
        Ok(writer) => writer,
        Err(error) => return bad_request(error.to_string()).into_response(),
    };
    let message_item = |role: &str, text: &str, source: &Value| {
        let provider = source
            .get("model")
            .and_then(|model| model.get("providerID"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let model_id = source
            .get("model")
            .and_then(|model| model.get("id"))
            .and_then(Value::as_str)
            .map(str::to_string);
        RolloutItem::ResponseItem {
            payload: ResponseItemPayload::Message {
                id: source.get("id").and_then(Value::as_str).map(str::to_string),
                role: role.to_string(),
                content: json!(text),
                provider,
                model: model_id,
                stop_reason: None,
            },
            metadata: source
                .get("metadata")
                .filter(|value| value.is_object())
                .cloned(),
        }
    };
    for message in &messages {
        let message_type = message.get("type").and_then(Value::as_str).unwrap_or("");
        let text_of = |value: &Value| -> String {
            value
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_default()
        };
        match message_type {
            "user" | "system" => {
                let role = if message_type == "user" {
                    "user"
                } else {
                    "system"
                };
                let _ = writer
                    .append(message_item(role, &text_of(message), message))
                    .await;
            }
            "assistant" => {
                let content = message
                    .get("content")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let text: String = content
                    .iter()
                    .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
                    .map(text_of)
                    .collect::<Vec<_>>()
                    .join("");
                let _ = writer
                    .append(message_item("assistant", &text, message))
                    .await;
                for part in &content {
                    match part.get("type").and_then(Value::as_str) {
                        Some("reasoning") => {
                            let _ = writer
                                .append(RolloutItem::ResponseItem {
                                    payload: ResponseItemPayload::Reasoning {
                                        id: None,
                                        summary: vec![ReasoningSummary {
                                            text: text_of(part),
                                        }],
                                        content: None,
                                    },
                                    metadata: None,
                                })
                                .await;
                        }
                        Some("tool") => {
                            let call_id = part
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("call")
                                .to_string();
                            let name = part
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let input = part
                                .get("state")
                                .and_then(|state| state.get("input"))
                                .cloned()
                                .unwrap_or(Value::Null);
                            let _ = writer
                                .append(RolloutItem::ResponseItem {
                                    payload: ResponseItemPayload::FunctionCall {
                                        id: None,
                                        call_id: call_id.clone(),
                                        name: name.clone(),
                                        arguments: serde_json::to_string(&input)
                                            .unwrap_or_default(),
                                        custom_header: None,
                                    },
                                    metadata: None,
                                })
                                .await;
                            let state = part.get("state").cloned().unwrap_or(Value::Null);
                            let (output, is_error) = (
                                state
                                    .get("output")
                                    .or_else(|| state.get("error"))
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                                state.get("status").and_then(Value::as_str) == Some("error"),
                            );
                            let _ = writer
                                .append(RolloutItem::ResponseItem {
                                    payload: ResponseItemPayload::FunctionCallOutput {
                                        call_id,
                                        name,
                                        output,
                                        is_error,
                                    },
                                    metadata: None,
                                })
                                .await;
                        }
                        _ => {}
                    }
                }
                if let Some(tokens) = message.get("tokens") {
                    let _ = writer
                        .append(RolloutItem::TokenUsageRecord {
                            payload: stark_store::rollout::TokenUsagePayload {
                                input_tokens: tokens
                                    .get("input")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0),
                                output_tokens: tokens
                                    .get("output")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0),
                                cached_tokens: tokens
                                    .get("cache")
                                    .and_then(|cache| cache.get("read"))
                                    .and_then(Value::as_u64),
                                reasoning_tokens: tokens.get("reasoning").and_then(Value::as_u64),
                                total_tokens: None,
                                cost: message.get("cost").and_then(Value::as_f64),
                                source: None,
                            },
                        })
                        .await;
                }
            }
            "agent-switched" => {
                let _ = writer
                    .append(RolloutItem::EventMsg {
                        payload: stark_store::rollout::EventMsgPayload::AgentSwitched {
                            agent: text_of(message.get("agent").unwrap_or(&Value::Null)),
                            previous: message
                                .get("previous")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                        },
                    })
                    .await;
            }
            "model-switched" => {
                let _ = writer
                    .append(RolloutItem::EventMsg {
                        payload: stark_store::rollout::EventMsgPayload::ModelSwitched {
                            model: session_model_string(message.get("model")),
                            previous: message
                                .get("previous")
                                .map(|previous| session_model_string(Some(previous))),
                        },
                    })
                    .await;
            }
            "skill" => {
                let _ = writer
                    .append(RolloutItem::EventMsg {
                        payload: stark_store::rollout::EventMsgPayload::Skill {
                            skill: message
                                .get("skill")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            name: message
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            text: text_of(message),
                        },
                    })
                    .await;
            }
            "synthetic" => {
                let _ = writer
                    .append(RolloutItem::EventMsg {
                        payload: stark_store::rollout::EventMsgPayload::Synthetic {
                            text: text_of(message),
                            description: message
                                .get("description")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                            metadata: message.get("metadata").cloned(),
                        },
                    })
                    .await;
            }
            "location-switched" => {
                let directory = message
                    .get("location")
                    .and_then(|location| location.get("directory"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if directory.is_empty() {
                    // Upstream AbsolutePath is required; never
                    // fabricate an empty-directory record.
                    continue;
                }
                let _ = writer
                    .append(RolloutItem::EventMsg {
                        payload: stark_store::rollout::EventMsgPayload::LocationSwitched {
                            directory,
                            project_id: message
                                .get("projectID")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                            previous_directory: message
                                .get("previous")
                                .and_then(|previous| previous.get("location"))
                                .and_then(|location| location.get("directory"))
                                .and_then(Value::as_str)
                                .map(str::to_string),
                            previous_project_id: message
                                .get("previous")
                                .and_then(|previous| previous.get("projectID"))
                                .and_then(Value::as_str)
                                .map(str::to_string),
                        },
                    })
                    .await;
            }
            "shell" => {
                let shell_id = message
                    .get("shellID")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if shell_id.is_empty() {
                    continue;
                }
                let has_completed = message
                    .get("time")
                    .and_then(|time| time.get("completed"))
                    .is_some();
                // Upstream statuses are a closed union; sanitize
                // instead of storing arbitrary strings.
                let status = match message.get("status").and_then(Value::as_str) {
                    Some("exited") => "exited",
                    Some("timeout") => "timeout",
                    Some("killed") => "killed",
                    Some(_) => "running",
                    None if has_completed => "exited",
                    None => "running",
                }
                .to_string();
                let _ = writer
                    .append(RolloutItem::EventMsg {
                        payload: stark_store::rollout::EventMsgPayload::ShellStarted {
                            shell_id: shell_id.clone(),
                            command: message
                                .get("command")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            status: "running".to_string(),
                            metadata: message.get("metadata").cloned(),
                            info: None,
                        },
                    })
                    .await;
                if message
                    .get("time")
                    .and_then(|time| time.get("completed"))
                    .is_some()
                {
                    let output = message.get("output");
                    let _ = writer
                        .append(RolloutItem::EventMsg {
                            payload: stark_store::rollout::EventMsgPayload::ShellEnded {
                                shell_id,
                                status,
                                exit: message.get("exit").and_then(Value::as_i64),
                                output: output
                                    .and_then(|value| value.get("output"))
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                                truncated: output
                                    .and_then(|value| value.get("truncated"))
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                                output_cursor: output
                                    .and_then(|value| value.get("cursor"))
                                    .and_then(Value::as_i64),
                                output_size: output
                                    .and_then(|value| value.get("size"))
                                    .and_then(Value::as_i64),
                                info: None,
                            },
                        })
                        .await;
                }
            }
            "idle" => {
                let outcome = match message
                    .get("outcome")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                {
                    "failed" => Some(stark_store::rollout::IdleOutcome::Failed),
                    "interrupted" => Some(stark_store::rollout::IdleOutcome::Interrupted),
                    "succeeded" => Some(stark_store::rollout::IdleOutcome::Succeeded),
                    _ => None,
                };
                if let Some(outcome) = outcome {
                    let error = message.get("error").map(parse_imported_session_error);
                    let _ = writer
                        .append(RolloutItem::EventMsg {
                            payload: stark_store::rollout::EventMsgPayload::Idle { outcome, error },
                        })
                        .await;
                }
            }
            "compaction" => {
                // Upstream status/reason are closed literals; coerce
                // anything else instead of storing invalid values.
                let status = match message.get("status").and_then(Value::as_str) {
                    Some("running") => "running",
                    Some("failed") => "failed",
                    _ => "completed",
                }
                .to_string();
                let reason = match message.get("reason").and_then(Value::as_str) {
                    Some("auto") => "auto",
                    _ => "manual",
                }
                .to_string();
                let tokens = message.get("tokens");
                let error = (status == "failed")
                    .then(|| message.get("error"))
                    .flatten()
                    .map(parse_imported_session_error);
                let _ = writer
                    .append(RolloutItem::Compacted {
                        payload: stark_store::rollout::CompactedPayload {
                            // Completed summaries live in `summary`
                            // (upstream message field); `text` is only
                            // the ended-event field / legacy fallback.
                            summary: if status == "running" {
                                String::new()
                            } else {
                                message
                                    .get("summary")
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                                    .unwrap_or_else(|| text_of(message))
                            },
                            retained_tail: Vec::new(),
                            status,
                            reason,
                            keep_id: None,
                            recent: None,
                            model: message
                                .get("model")
                                .map(|model| session_model_string(Some(model)))
                                .filter(|value| !value.is_empty()),
                            input_tokens: tokens
                                .and_then(|tokens| tokens.get("input"))
                                .and_then(Value::as_u64),
                            output_tokens: tokens
                                .and_then(|tokens| tokens.get("output"))
                                .and_then(Value::as_u64),
                            reasoning_tokens: tokens
                                .and_then(|tokens| tokens.get("reasoning"))
                                .and_then(Value::as_u64),
                            cache_read_tokens: tokens
                                .and_then(|tokens| tokens.get("cache"))
                                .and_then(|cache| cache.get("read"))
                                .and_then(Value::as_u64),
                            cache_write_tokens: tokens
                                .and_then(|tokens| tokens.get("cache"))
                                .and_then(|cache| cache.get("write"))
                                .and_then(Value::as_u64),
                            error,
                            metadata: message.get("metadata").cloned(),
                            native: message.get("native").cloned(),
                            input_id: message
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|value| !value.is_empty())
                                .map(str::to_string),
                            credential_id: message
                                .get("credentialID")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                            cost: message.get("cost").and_then(Value::as_f64),
                        },
                    })
                    .await;
            }
            // Unsupported message types are skipped on import;
            // Stark's history lowering needs only
            // user/assistant/tool/compaction items.
            _ => {}
        }
    }
    drop(writer);
    let _ = state.store.sync_blob_refs_from_rollout(&session_id).await;
    if stark_config::flags::enabled("sqlite_fts") {
        let _ = state.store.index_session(&session_id).await;
    }
    match session_row(&state, &session_id).await {
        Ok(row) => {
            let active_provider = state.config.active_provider();
            let role = row
                .get("agent_key")
                .and_then(Value::as_str)
                .map(str::to_string);
            Json(json!({
                "data": session_info_with_goal(&state, &row, role.as_deref(), &active_provider).await
            }))
            .into_response()
        }
        Err(response) => response.into_response(),
    }
}

// ---------------------------------------------------------------------------
// Blob + media (experimental) — upstream handlers/blob.ts over the
// stark-store media_blob table.
// DIVERGES FROM vendor/opencode (packages/server/src/handlers/blob.ts):
// blob IDs are the content
// hash (upstream ids are random `blob_…` rows sharing one file per
// hash; Stark collapses to one row per hash), image/video dimensions
// and durations are not probed, list cursors are offsets carrying no
// filter (upstream anchors carry filter+direction). Media routes and
// delete are reference-gated via blob_ref (recorded at user-message
// externalization, synced on fork/import, released on delete/revert).

fn blob_info_json(info: &stark_store::BlobInfo) -> Value {
    let ty = if info.mime.starts_with("image/") {
        "image"
    } else if info.mime.starts_with("video/") {
        "video"
    } else if info.mime.starts_with("audio/") {
        "audio"
    } else {
        "file"
    };
    let mut value = json!({
        "type": ty,
        "id": info.hash,
        "hash": info.hash,
        "mime": info.mime,
        "bytes": info.size,
        "time": {"created": info.created_at, "updated": info.created_at},
    });
    if let Some(name) = &info.name {
        value["name"] = json!(name);
    }
    if let Some(metadata) = &info.metadata {
        value["metadata"] = metadata.clone();
    }
    value
}

fn blob_http_error(error: stark_store::StoreError) -> Response {
    match error {
        stark_store::StoreError::Invalid(message) => {
            (StatusCode::BAD_REQUEST, Json(json!({"error": message}))).into_response()
        }
        other => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": other.to_string(), "service": "blob"})),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize, Default)]
struct BlobListQuery {
    #[serde(default)]
    #[allow(dead_code)]
    session_id: Option<String>,
    #[serde(default)]
    mime: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    cursor: Option<String>,
}

async fn blob_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<BlobListQuery>,
) -> Response {
    // Offset cursor (documented divergence from upstream anchors).
    let offset: usize = match &query.cursor {
        Some(cursor) => {
            let Some(bytes) = hex_decode(cursor) else {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "invalid cursor"})),
                )
                    .into_response();
            };
            let parsed: Result<Value, _> = serde_json::from_slice(&bytes);
            parsed
                .ok()
                .and_then(|v| v.get("o").and_then(Value::as_u64))
                .map(|o| o as usize)
                .unwrap_or(0)
        }
        None => 0,
    };
    let limit = query.limit.unwrap_or(50);
    match state
        .store
        .list_blobs(query.mime.as_deref(), Some(limit + 1), offset)
        .await
    {
        Ok(mut rows) => {
            let has_next = rows.len() > limit;
            rows.truncate(limit);
            let mut cursor = json!({});
            if has_next {
                let next_offset = offset + rows.len();
                cursor["next"] = json!(hex_encode(
                    serde_json::to_string(&json!({"o": next_offset}))
                        .unwrap_or_default()
                        .as_bytes()
                ));
            }
            if offset > 0 {
                cursor["previous"] = json!(hex_encode(
                    serde_json::to_string(&json!({"o": offset.saturating_sub(limit)}))
                        .unwrap_or_default()
                        .as_bytes()
                ));
            }
            Json(json!({
                "data": rows.iter().map(blob_info_json).collect::<Vec<_>>(),
                "cursor": cursor,
            }))
            .into_response()
        }
        Err(error) => blob_http_error(error),
    }
}

#[derive(Debug, Deserialize, Default)]
struct BlobCreateQuery {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
}

async fn blob_create_handler(
    State(state): State<ServerState>,
    Query(query): Query<BlobCreateQuery>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Some(session_id) = &query.session_id
        && state
            .store
            .get_chat(session_id)
            .await
            .ok()
            .flatten()
            .is_none()
    {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    let claimed = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    match state.store.put_blob(&body, claimed).await {
        Ok(mut info) => {
            if let Some(name) = &query.name {
                match state
                    .store
                    .update_blob_meta(&info.hash, Some(Some(name.as_str())), None)
                    .await
                {
                    Ok(Some(updated)) => info = updated,
                    Ok(None) => {
                        return not_found(format!("blob not found: {}", info.hash)).into_response();
                    }
                    Err(error) => return blob_http_error(error),
                }
            }
            Json(json!({"data": blob_info_json(&info)})).into_response()
        }
        Err(error) => blob_http_error(error),
    }
}

async fn blob_get_handler(
    State(state): State<ServerState>,
    Path(blob_id): Path<String>,
) -> Response {
    match state.store.blob_info(&blob_id).await {
        Ok(Some(info)) => Json(json!({"data": blob_info_json(&info)})).into_response(),
        Ok(None) => not_found(format!("blob not found: {blob_id}")).into_response(),
        Err(error) => blob_http_error(error),
    }
}

/// Byte-range parse ported from upstream `handlers/range.ts`:
/// `None` = serve whole body, `Some(Err(()))` = unsatisfiable.
fn blob_parse_range(header: Option<&str>, size: i64) -> Option<Result<(i64, i64), ()>> {
    let header = header?.trim();
    let rest = header.strip_prefix("bytes=")?;
    let (start_s, end_s) = rest.split_once('-')?;
    let start_s = start_s.trim();
    let end_s = end_s.trim();
    if start_s.is_empty() && end_s.is_empty() {
        return None;
    }
    if start_s.is_empty() {
        let suffix: i64 = end_s.parse().ok()?;
        if suffix == 0 || size == 0 {
            return Some(Err(()));
        }
        return Some(Ok(((size - suffix).max(0), size - 1)));
    }
    let start: i64 = start_s.parse().ok()?;
    let end: i64 = if end_s.is_empty() {
        size - 1
    } else {
        end_s.parse().ok()?
    };
    if start > end || start >= size {
        return Some(Err(()));
    }
    Some(Ok((start, end.min(size - 1))))
}

async fn blob_content_response(
    state: &ServerState,
    blob_id: &str,
    headers: &HeaderMap,
) -> Response {
    let info = match state.store.blob_info(blob_id).await {
        Ok(Some(info)) => info,
        Ok(None) => return not_found(format!("blob not found: {blob_id}")).into_response(),
        Err(error) => return blob_http_error(error),
    };
    let etag = format!("\"{}\"", info.hash);
    let mut response_headers: Vec<(String, String)> = vec![
        (
            "content-type".to_string(),
            if info.mime.to_ascii_lowercase().contains("html")
                || info.mime.to_ascii_lowercase().contains("javascript")
                || info.mime.to_ascii_lowercase().ends_with("+xml")
                || info.mime.to_ascii_lowercase().contains("/xml")
            {
                "text/plain; charset=utf-8".to_string()
            } else {
                info.mime.clone()
            },
        ),
        ("content-disposition".to_string(), "attachment".to_string()),
        (
            "content-security-policy".to_string(),
            "default-src 'none'; img-src 'self'; media-src 'self'; sandbox".to_string(),
        ),
        ("referrer-policy".to_string(), "no-referrer".to_string()),
        ("x-content-type-options".to_string(), "nosniff".to_string()),
        (
            "cache-control".to_string(),
            "private, max-age=31536000, immutable".to_string(),
        ),
        ("etag".to_string(), etag.clone()),
        ("accept-ranges".to_string(), "bytes".to_string()),
    ];
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok());
    if if_none_match.is_some_and(|value| {
        value
            .split(',')
            .any(|tag| tag.trim() == "*" || tag.trim().trim_start_matches("W/") == etag)
    }) {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        for (key, value) in &response_headers {
            if let Ok(name) = HeaderName::from_bytes(key.as_bytes())
                && let Ok(val) = HeaderValue::from_str(value)
            {
                response.headers_mut().insert(name, val);
            }
        }
        return response;
    }
    let range_header = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let if_range = headers.get(header::IF_RANGE).and_then(|v| v.to_str().ok());
    let range = if if_range.is_none_or(|value| value.trim() == etag) {
        blob_parse_range(range_header, info.size)
    } else {
        None
    };
    let (start, end, status) = match range {
        Some(Err(())) => {
            let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{}", info.size))
                    .unwrap_or_else(|_| HeaderValue::from_static("bytes */0")),
            );
            return response;
        }
        Some(Ok((start, end))) => (start, end, StatusCode::PARTIAL_CONTENT),
        None => (0, info.size - 1, StatusCode::OK),
    };
    let data = match state.store.get_blob(blob_id).await {
        Ok(Some(blob)) => blob.data,
        Ok(None) => return not_found(format!("blob not found: {blob_id}")).into_response(),
        Err(error) => return blob_http_error(error),
    };
    let slice = if info.size == 0 || data.is_empty() || start as usize >= data.len() {
        Vec::new()
    } else {
        data[start as usize..=(end as usize).min(data.len() - 1)].to_vec()
    };
    if status == StatusCode::PARTIAL_CONTENT {
        response_headers.push((
            "content-range".to_string(),
            format!("bytes {start}-{end}/{}", info.size),
        ));
    }
    let mut response = (status, slice).into_response();
    for (key, value) in &response_headers {
        if let Ok(name) = HeaderName::from_bytes(key.as_bytes())
            && let Ok(val) = HeaderValue::from_str(value)
        {
            response.headers_mut().insert(name, val);
        }
    }
    response
}

async fn blob_content_handler(
    State(state): State<ServerState>,
    Path(blob_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    blob_content_response(&state, &blob_id, &headers).await
}

fn media_not_found(hash: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "_tag": "FileNotFoundError",
            "path": format!("/api/experimental/media/{hash}"),
            "message": format!("Media blob not found: {hash}"),
        })),
    )
        .into_response()
}

async fn media_get_handler(
    State(state): State<ServerState>,
    Path(hash): Path<String>,
    headers: HeaderMap,
) -> Response {
    // Upstream media.get serves only blobs a message still references.
    match state.store.blob_is_referenced(&hash).await {
        Ok(true) => match state.store.blob_info(&hash).await {
            Ok(Some(_)) => blob_content_response(&state, &hash, &headers).await,
            Ok(None) => media_not_found(&hash),
            Err(error) => blob_http_error(error),
        },
        Ok(false) => media_not_found(&hash),
        Err(stark_store::StoreError::Invalid(_)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "_tag": "InvalidRequestError",
                "message": format!("Invalid media hash: {hash}"),
                "field": "hash",
            })),
        )
            .into_response(),
        Err(error) => blob_http_error(error),
    }
}

async fn blob_update_handler(
    State(state): State<ServerState>,
    Path(blob_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    const METADATA_LIMIT: usize = 100 * 1024;
    let metadata = request.get("metadata").filter(|value| !value.is_null());
    if let Some(metadata) = metadata
        && serde_json::to_string(metadata)
            .map(|text| text.len())
            .unwrap_or(usize::MAX)
            > METADATA_LIMIT
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("metadata must be at most {METADATA_LIMIT} bytes as JSON"),
                "field": "metadata",
            })),
        )
            .into_response();
    }
    let name = request.get("name").and_then(Value::as_str);
    let has_name = request.get("name").is_some();
    let result = state
        .store
        .update_blob_meta(&blob_id, has_name.then_some(name), metadata.map(Some))
        .await;
    match result {
        Ok(Some(info)) => Json(json!({"data": blob_info_json(&info)})).into_response(),
        Ok(None) => not_found(format!("blob not found: {blob_id}")).into_response(),
        Err(error) => blob_http_error(error),
    }
}

async fn blob_remove_handler(
    State(state): State<ServerState>,
    Path(blob_id): Path<String>,
) -> Response {
    // Upstream remove refuses while a blob_ref links the blob to a
    // session (ConflictError), checked atomically with the delete.
    match state.store.delete_blob_if_unreferenced(&blob_id).await {
        Ok(stark_store::BlobDelete::Deleted) => StatusCode::NO_CONTENT.into_response(),
        Ok(stark_store::BlobDelete::NotFound) => {
            not_found(format!("blob not found: {blob_id}")).into_response()
        }
        Ok(stark_store::BlobDelete::Referenced) => (
            StatusCode::CONFLICT,
            Json(json!({
                "_tag": "ConflictError",
                "message": format!("Blob {blob_id} is still referenced by a session"),
                "resource": blob_id,
            })),
        )
            .into_response(),
        Err(error) => blob_http_error(error),
    }
}

// ---------------------------------------------------------------------------
// Session Tier-2 surface: interrupt/switch/move/view/environment/
// compact/command/skill/synthetic/shell/background + instruction
// entries. Delivery reuse: admit_chat_input (steer/queue inbox) and
// enqueue_follow_up (typed kinds) from the follow-up machinery.

// ---------------------------------------------------------------------------
// Spaces (upstream experimental.space.*): revisioned KV sync. Stream
// ids are chat ids (Stark's per-chat SSE); see space_store.rs.

fn space_invalid(message: &str, field: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"_tag": "InvalidRequestError", "message": message, "field": field})),
    )
        .into_response()
}

fn valid_space_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn valid_space_key(key: &str) -> bool {
    !key.is_empty() && key.chars().count() <= 1024
}

fn repeated_space(names: &[String]) -> bool {
    let unique: std::collections::HashSet<&String> = names.iter().collect();
    unique.len() != names.len()
}

async fn space_write_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    let Some(changes) = request.get("changes").and_then(Value::as_array) else {
        return space_invalid("changes are required", "changes");
    };
    if changes.is_empty() || changes.len() > 1024 {
        return space_invalid("changes must contain 1 to 1024 entries", "changes");
    }
    let mut total_bytes = 0usize;
    let mut parsed: Vec<(String, String, Option<String>)> = Vec::new();
    for change in changes {
        let space = change.get("space").and_then(Value::as_str).unwrap_or("");
        let key = change.get("key").and_then(Value::as_str).unwrap_or("");
        if !valid_space_name(space) {
            return space_invalid("invalid space name", "changes");
        }
        if !valid_space_key(key) {
            return space_invalid("invalid space key", "changes");
        }
        let value = match change.get("value") {
            Some(Value::Null) | None => None,
            Some(Value::String(text)) => {
                total_bytes += text.len();
                Some(text.clone())
            }
            Some(_) => return space_invalid("change value must be a string or null", "changes"),
        };
        parsed.push((space.to_string(), key.to_string(), value));
    }
    if total_bytes > 1024 * 1024 {
        return space_invalid("Values exceed 1 MiB of UTF-8 in total", "changes");
    }
    match state.spaces.write(&parsed).await {
        Ok(spaces) => Json(json!({"spaces": spaces})).into_response(),
        Err(error) => bad_request(error).into_response(),
    }
}

async fn space_sync_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    let Some(spaces) = request.get("spaces").and_then(Value::as_array) else {
        return space_invalid("spaces are required", "spaces");
    };
    if spaces.is_empty() || spaces.len() > 100 {
        return space_invalid("spaces must contain 1 to 100 entries", "spaces");
    }
    let mut names: Vec<String> = Vec::new();
    let mut parsed: Vec<(String, Option<String>)> = Vec::new();
    for entry in spaces {
        let space = entry.get("space").and_then(Value::as_str).unwrap_or("");
        if !valid_space_name(space) {
            return space_invalid("invalid space name", "spaces");
        }
        names.push(space.to_string());
        parsed.push((
            space.to_string(),
            entry
                .get("cursor")
                .and_then(Value::as_str)
                .map(str::to_string),
        ));
    }
    if repeated_space(&names) {
        return space_invalid("Each space may appear only once", "spaces");
    }
    let pages = state.spaces.sync(&parsed).await;
    Json(json!({"pages": pages})).into_response()
}

async fn space_subscribe_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    let stream = request.get("stream").and_then(Value::as_str).unwrap_or("");
    let Some(spaces) = request.get("spaces").and_then(Value::as_array) else {
        return space_invalid("spaces are required", "spaces");
    };
    if spaces.is_empty() || spaces.len() > 100 {
        return space_invalid("spaces must contain 1 to 100 entries", "spaces");
    }
    let mut names: Vec<String> = Vec::new();
    let mut parsed: Vec<(String, String)> = Vec::new();
    for entry in spaces {
        let space = entry.get("space").and_then(Value::as_str).unwrap_or("");
        let cursor = entry.get("cursor").and_then(Value::as_str).unwrap_or("");
        if !valid_space_name(space) {
            return space_invalid("invalid space name", "spaces");
        }
        names.push(space.to_string());
        parsed.push((space.to_string(), cursor.to_string()));
    }
    if repeated_space(&names) {
        return space_invalid("Each space may appear only once", "spaces");
    }
    if state.spaces.subscribe(stream, &parsed).await {
        StatusCode::NO_CONTENT.into_response()
    } else {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "_tag": "InvalidRequestError",
                "message": "No open event stream has this ID",
                "kind": "stream_not_found",
                "field": "stream",
            })),
        )
            .into_response()
    }
}

async fn space_unsubscribe_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    let stream = request.get("stream").and_then(Value::as_str).unwrap_or("");
    let Some(spaces) = request.get("spaces").and_then(Value::as_array) else {
        return space_invalid("spaces are required", "spaces");
    };
    if spaces.is_empty() || spaces.len() > 100 {
        return space_invalid("spaces must contain 1 to 100 entries", "spaces");
    }
    let names: Vec<String> = spaces
        .iter()
        .map(|entry| entry.as_str().unwrap_or_default().to_string())
        .collect();
    if repeated_space(&names) {
        return space_invalid("Each space may appear only once", "spaces");
    }
    if state.spaces.unsubscribe(stream, &names) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "_tag": "InvalidRequestError",
                "message": "No open event stream has this ID",
                "kind": "stream_not_found",
                "field": "stream",
            })),
        )
            .into_response()
    }
}

async fn space_reset_handler(State(state): State<ServerState>) -> Response {
    match state.spaces.reset_epoch().await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => bad_request(error).into_response(),
    }
}

/// Upstream `rpc.call` (`POST /api/rpc/:rpcID/:method`): dispatch to
/// the currently registered plugin RPC. Never waits for plugin
/// activation (async-load law) — internal definitions register at
/// startup, so an unknown id is `rpc.unavailable`.
async fn rpc_call_handler(
    Path((rpc_id, method)): Path<(String, String)>,
    Json(request): Json<Value>,
) -> Response {
    let input = request.get("input").cloned();
    match stark_core::plugins::rpc_call(&rpc_id, &method, input).await {
        Ok(output) => Json(json!({"output": output})).into_response(),
        Err(failure) => {
            let internal = matches!(
                failure.error_type.as_str(),
                "rpc.internal" | "rpc.invalid_output"
            );
            let mut body = json!({
                "_tag": if internal { "RpcInternalError" } else { "RpcError" },
                "type": failure.error_type,
                "message": failure.message,
            });
            if let Some(data) = failure.data {
                body["data"] = data;
            }
            (
                if internal {
                    StatusCode::INTERNAL_SERVER_ERROR
                } else {
                    StatusCode::BAD_REQUEST
                },
                Json(body),
            )
                .into_response()
        }
    }
}

async fn session_interrupt_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if session_row(&state, &session_id).await.is_err() {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    let was_running =
        state.runs.is_running(&session_id) || stark_core::child_run_active(&session_id);
    if query.get("resume").is_some_and(|value| value == "true") {
        // Resume pending steer/control items: cancel only the run.
        state.runs.cancel(&session_id);
        stark_core::cancel_child_run(&session_id);
    } else {
        stop_tree(&state, &session_id).await;
    }
    Json(json!({"interrupted": was_running})).into_response()
}

/// Last run-resolved agent from the rollout (`AgentContext`
/// records).
///
/// DIVERGES FROM vendor/opencode (packages/core/src/session/store.ts):
/// upstream's fallback is the newest completed, error-free
/// assistant's agent (`lastAssistantAfter`); Stark records the
/// run-resolved agent at turn start instead, so a crashed/failed
/// turn still counts and a run without a definition hash is
/// invisible here. In practice the run loop also persists the
/// resolved agent to the chats row, so this rarely fires.
fn rollout_last_agent_key(harness_root: &std::path::Path, chat_id: &str) -> Option<String> {
    let path = stark_store::rollout::find_rollout(harness_root, chat_id)?;
    let lines = stark_store::rollout::read_rollout(&path);
    lines.iter().rev().find_map(|line| {
        if let stark_store::rollout::RolloutItem::EventMsg {
            payload: stark_store::rollout::EventMsgPayload::AgentContext { agent_key, .. },
        } = &line.item
        {
            Some(agent_key.trim().to_ascii_lowercase())
        } else {
            None
        }
    })
}

/// Appends a switch record to the session rollout
/// (upstream: the projector records the switched message when the
/// durable selected event commits).
async fn record_rollout_event_msg(
    state: &ServerState,
    row: &Value,
    chat_id: &str,
    payload: stark_store::rollout::EventMsgPayload,
) -> Result<(), String> {
    let workspace_id = row
        .get("workspaceId")
        .and_then(Value::as_str)
        .unwrap_or("ws-harness")
        .to_string();
    let workspace = row
        .get("workspacePath")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state.harness_root.clone());
    let model = row
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let item = stark_store::rollout::RolloutItem::EventMsg { payload };
    match stark_store::rollout::RolloutWriter::open(
        &state.harness_root,
        chat_id,
        &workspace_id,
        &workspace,
        &model,
    )
    .await
    {
        Ok(mut writer) => {
            let ordinal = writer
                .append(item)
                .await
                .map_err(|error| error.to_string())?;
            let relative = writer.relative_path(&state.harness_root);
            let _ = state
                .store
                .record_rollout(chat_id, &relative, ordinal as i64, None)
                .await;
            Ok(())
        }
        Err(stark_store::StoreError::Locked(_)) => {
            // DIVERGES FROM vendor/opencode (packages/core/src/session/projector.ts):
            // upstream's projector appends inside the durable-event
            // transaction; a live Stark run holds the rollout writer
            // lock, so the switch record goes through the store's
            // unlocked append (tail repair + raw ordinal scan +
            // follower broadcast; the locked writer rescans on its
            // next append, so ordinals never collide). Switch
            // callers write before the chats-row update, so a
            // failed update can leave a record ahead of the stored
            // value; the move caller writes after applying (see
            // session_move_handler). Upstream's event-first order
            // is replayable by seq in both cases.
            let ordinal = stark_store::rollout::append_rollout_item_unlocked(
                &state.harness_root,
                chat_id,
                item,
            )
            .await
            .map_err(|error| error.to_string())?;
            if let Some(path) = stark_store::rollout::find_rollout(&state.harness_root, chat_id) {
                let relative = path
                    .strip_prefix(&state.harness_root)
                    .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| path.to_string_lossy().to_string());
                let _ = state
                    .store
                    .record_rollout(chat_id, &relative, ordinal as i64, None)
                    .await;
            }
            Ok(())
        }
        Err(error) => Err(error.to_string()),
    }
}

fn switch_record_error(error: String) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": error})),
    )
        .into_response()
}

async fn session_switch_agent_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let row = match session_row(&state, &session_id).await {
        Ok(row) => row,
        Err(response) => return response.into_response(),
    };
    let Some(agent_raw) = request.get("agent").and_then(Value::as_str) else {
        return bad_request("agent is required".to_string()).into_response();
    };
    // DIVERGES FROM vendor/opencode (packages/schema/src/agent.ts):
    // upstream Agent.ID is an exact-match branded string; Stark
    // agent keys are registry-lowercased, so input is trimmed +
    // ASCII-lowercased before compare/store/record.
    let agent = agent_raw.trim().to_ascii_lowercase();
    if agent.is_empty() {
        return bad_request("agent is required".to_string()).into_response();
    }
    let previous = row
        .get("agentKey")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string);
    // Upstream no-ops when the effective current agent matches:
    // stored agent, else the last run's resolved agent.
    let current = previous
        .clone()
        .or_else(|| rollout_last_agent_key(&state.harness_root, &session_id));
    if current.as_deref() == Some(agent.as_str()) {
        return StatusCode::NO_CONTENT.into_response();
    }
    if let Err(error) = record_rollout_event_msg(
        &state,
        &row,
        &session_id,
        stark_store::rollout::EventMsgPayload::AgentSwitched {
            agent: agent.clone(),
            previous: previous.clone(),
        },
    )
    .await
    {
        return switch_record_error(error);
    }
    match state.store.set_chat_agent(&session_id, &agent).await {
        Ok(()) => {
            let mut data = json!({"sessionID": session_id, "agent": agent});
            if let Some(previous) = previous {
                data["previous"] = json!(previous);
            }
            emit_session_event(
                &state,
                &session_id,
                ServerEvent::new("session.agent.selected", data),
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

async fn session_switch_model_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let row = match session_row(&state, &session_id).await {
        Ok(row) => row,
        Err(response) => return response.into_response(),
    };
    // Upstream requires a full Model.Ref object at decode; a
    // missing/empty ref is a 400, never a silent model clear.
    let model_ref_valid = request
        .get("model")
        .and_then(|model| {
            Some((
                model
                    .get("providerID")?
                    .as_str()
                    .filter(|v| !v.is_empty())?,
                model.get("id")?.as_str().filter(|v| !v.is_empty())?,
            ))
        })
        .is_some();
    if !model_ref_valid {
        return bad_request("model is required".to_string()).into_response();
    }
    let model = session_model_string(request.get("model"));
    let active_provider = state.config.active_provider();
    let new_ref = session_model_ref(&model, &active_provider);
    let previous_string = row
        .get("model")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let previous_ref = previous_string
        .as_deref()
        .and_then(|value| session_model_ref(value, &active_provider));
    // Upstream no-ops when provider/id/variant all match.
    let unchanged = match (&new_ref, &previous_ref) {
        (Some(new), Some(previous)) => {
            new["providerID"] == previous["providerID"]
                && new["id"] == previous["id"]
                && new["variant"].as_str().unwrap_or("default")
                    == previous["variant"].as_str().unwrap_or("default")
        }
        _ => false,
    };
    if unchanged {
        return StatusCode::NO_CONTENT.into_response();
    }
    // Record the resolved refs (provider always present) so the
    // projection round-trips the same Model.Ref the event carries.
    let recorded_model = new_ref
        .as_ref()
        .map(|reference| session_model_string(Some(reference)));
    let recorded_previous = previous_ref
        .as_ref()
        .map(|reference| session_model_string(Some(reference)));
    if let Some(recorded_model) = recorded_model
        && let Err(error) = record_rollout_event_msg(
            &state,
            &row,
            &session_id,
            stark_store::rollout::EventMsgPayload::ModelSwitched {
                model: recorded_model,
                previous: recorded_previous,
            },
        )
        .await
    {
        return switch_record_error(error);
    }
    match state.store.set_chat_model(&session_id, &model).await {
        Ok(true) => {
            if let Some(new_ref) = new_ref {
                let mut data = json!({"sessionID": session_id, "model": new_ref});
                if let Some(previous_ref) = previous_ref {
                    data["previous"] = json!(previous_ref);
                }
                emit_session_event(
                    &state,
                    &session_id,
                    ServerEvent::new("session.model.selected", data),
                );
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => not_found(format!("session not found: {session_id}")).into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

async fn session_move_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let row = match session_row(&state, &session_id).await {
        Ok(row) => row,
        Err(response) => return response.into_response(),
    };
    let workspace_path = row
        .get("workspacePath")
        .or_else(|| row.get("workspace_path"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let workspace_id = row
        .get("workspaceId")
        .or_else(|| row.get("workspace_id"))
        .and_then(Value::as_str)
        .unwrap_or("ws-harness")
        .to_string();
    let ctx = stark_tools::ToolContext::new(
        if workspace_path.is_empty() {
            state.harness_root.clone()
        } else {
            PathBuf::from(&workspace_path)
        },
        session_id.clone(),
        state.questions.clone(),
    )
    .with_harness_root(state.harness_root.clone())
    .with_workspace_id(workspace_id)
    .with_scope(
        row.get("mode")
            .and_then(Value::as_str)
            .unwrap_or("build")
            .to_string(),
    );
    let mut args = request.clone();
    if let Some(object) = args.as_object_mut() {
        object.insert("sessionID".to_string(), json!(session_id));
    }
    // Upstream delivery is `steer|queue` (default steer); Stark
    // applies immediately either way (see marker below) but rejects
    // other values at decode like the upstream schema.
    if let Some(delivery) = request.get("delivery")
        && !matches!(delivery, Value::String(value) if matches!(value.as_str(), "steer" | "queue"))
    {
        return bad_request("delivery must be steer or queue".to_string()).into_response();
    }
    let outcome = stark_tools::opencode_tools::session_move(&ctx, &args).await;
    if outcome.is_error {
        return bad_request(outcome.content).into_response();
    }
    // Upstream settles the source location's forms on move.
    state.forms.cancel_session(&session_id).await;
    // DIVERGES FROM vendor/opencode (packages/core/src/session/move.ts):
    // upstream resolves the destination project and computes
    // subpath relative to it, hands active executions an inbox move
    // applied at step boundaries, cascades to child sessions, and
    // probes destination configuration (DestinationUnavailable).
    // Stark applies the move immediately via the session_move tool,
    // re-roots the project at the target directory, has no
    // subpath/workspaceID (sandbox identity) model, and codemode
    // session.move is not record-equivalent. The record/event are
    // written after the tool applies the move; if recording fails
    // the applied move stands (warned) rather than reporting
    // failure for a succeeded move.
    let post_row = state.store.get_chat(&session_id).await.ok().flatten();
    // The tool's outcome metadata is authoritative for the
    // destination it applied; the re-read row is only a fallback.
    let directory = outcome
        .metadata
        .as_ref()
        .and_then(|meta| meta.get("directory"))
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .or_else(|| {
            post_row
                .as_ref()
                .and_then(|row| row.get("workspacePath"))
                .and_then(Value::as_str)
                .filter(|path| !path.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_default();
    let project_id = outcome
        .metadata
        .as_ref()
        .and_then(|meta| meta.get("workspaceID"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            post_row
                .as_ref()
                .and_then(|row| row.get("workspaceId"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        });
    let previous_directory = (!workspace_path.is_empty())
        .then(|| workspace_path.clone())
        .or_else(|| Some(state.harness_root.to_string_lossy().to_string()));
    let previous_project_id = row
        .get("workspaceId")
        .or_else(|| row.get("workspace_id"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    if directory.is_empty() {
        tracing::warn!(
            "session move applied without a destination directory; skipping switch record for {session_id}"
        );
        return StatusCode::NO_CONTENT.into_response();
    }
    let record_row = post_row.as_ref().unwrap_or(&row);
    if let Err(error) = record_rollout_event_msg(
        &state,
        record_row,
        &session_id,
        stark_store::rollout::EventMsgPayload::LocationSwitched {
            directory: directory.clone(),
            project_id: project_id.clone(),
            previous_directory,
            previous_project_id,
        },
    )
    .await
    {
        tracing::warn!("session move applied but switch record failed for {session_id}: {error}");
    }
    let mut data = json!({
        "sessionID": session_id,
        "location": {"directory": directory},
    });
    if let Some(project_id_value) = project_id {
        data["projectID"] = json!(project_id_value);
    }
    emit_session_event(&state, &session_id, ServerEvent::new("session.moved", data));
    StatusCode::NO_CONTENT.into_response()
}

async fn session_view_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    if session_row(&state, &session_id).await.is_err() {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    let idle = request.get("idle").and_then(Value::as_i64).unwrap_or(0);
    push_watcher::push_on_viewed(&state, &session_id, idle).await;
    match state.store.set_chat_viewed(&session_id, idle).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

async fn session_environment_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    if session_row(&state, &session_id).await.is_err() {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    let mut vars = std::collections::BTreeMap::new();
    if let Some(object) = request.get("variables").and_then(Value::as_object) {
        for (key, value) in object {
            if let Some(text) = value.as_str() {
                vars.insert(key.clone(), text.to_string());
            }
        }
    }
    match state
        .store
        .set_session_environment(&session_id, &vars)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

fn session_delivery(request: &Value) -> Delivery {
    match request.get("delivery").and_then(Value::as_str) {
        Some("queue") => Delivery::Queue,
        _ => Delivery::Steer,
    }
}

async fn session_compact_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    if session_row(&state, &session_id).await.is_err() {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    let delivery = session_delivery(&request);
    let id = request
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string);
    match admit_chat_input(&state, &session_id, id.clone(), delivery, "/compact").await {
        Ok((admitted_id, _live)) => Json(json!({
            "data": {"id": admitted_id, "sessionID": session_id, "type": "compaction"}
        }))
        .into_response(),
        Err(error) => bad_request(error).into_response(),
    }
}

async fn session_command_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let row = match session_row(&state, &session_id).await {
        Ok(row) => row,
        Err(response) => return response.into_response(),
    };
    let name = request.get("name").and_then(Value::as_str).unwrap_or("");
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return bad_request("command name is required".to_string()).into_response();
    }
    if name == "goal" {
        // Goal plugin command (opencode.goal): registered commands run
        // before template lookup, like upstream command.transform.
        let text = request.get("text").and_then(Value::as_str).unwrap_or("");
        let title = row
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let attached = ["files", "agents", "skills"].iter().any(|key| {
            request
                .get(*key)
                .and_then(Value::as_array)
                .is_some_and(|items| !items.is_empty())
        });
        return match stark_core::plugins::goal_command(&state.store, &session_id, text, &title)
            .await
        {
            stark_core::plugins::GoalCommandOutcome::Error(message) => {
                bad_request(message).into_response()
            }
            stark_core::plugins::GoalCommandOutcome::Done => StatusCode::NO_CONTENT.into_response(),
            stark_core::plugins::GoalCommandOutcome::Synthetic {
                text,
                description: _,
                metadata: _,
                title,
            } if attached => {
                // Attachments present: kickoff goes through as the
                // user's prompt, not a synthetic (upstream branch).
                if let Some(title) = &title {
                    let _ = state.store.update_chat_title(&session_id, title).await;
                }
                let delivery = if request.get("delivery").and_then(Value::as_str) == Some("queue") {
                    Delivery::Queue
                } else {
                    Delivery::Steer
                };
                match admit_chat_input(&state, &session_id, None, delivery, &text).await {
                    Ok(_) => StatusCode::NO_CONTENT.into_response(),
                    Err(error) => bad_request(error).into_response(),
                }
            }
            stark_core::plugins::GoalCommandOutcome::Synthetic {
                text,
                description,
                metadata,
                title,
            } => {
                if let Some(title) = &title {
                    let _ = state.store.update_chat_title(&session_id, title).await;
                }
                let target = match canvas_target(&state, &row) {
                    Ok(target) => target,
                    Err(error) => return bad_request(error).into_response(),
                };
                let mut meta = metadata;
                if let Some(description) = &description {
                    meta["description"] = json!(description);
                }
                let input = RunInput {
                    id: next_input_id(),
                    text: text.clone(),
                    images: Vec::new(),
                };
                let delivery = if request.get("delivery").and_then(Value::as_str) == Some("queue") {
                    Delivery::Queue
                } else {
                    Delivery::Steer
                };
                match enqueue_follow_up(&state, &target, input, "synthetic", delivery, meta).await {
                    FollowUpOutcome::Rejected => {
                        bad_request("Goal kickoff conflicts with an existing record".to_string())
                            .into_response()
                    }
                    _ => StatusCode::NO_CONTENT.into_response(),
                }
            }
            stark_core::plugins::GoalCommandOutcome::Prompt { text, .. } => {
                let delivery = if request.get("delivery").and_then(Value::as_str) == Some("queue") {
                    Delivery::Queue
                } else {
                    Delivery::Steer
                };
                match admit_chat_input(&state, &session_id, None, delivery, &text).await {
                    Ok(_) => StatusCode::NO_CONTENT.into_response(),
                    Err(error) => bad_request(error).into_response(),
                }
            }
        };
    }
    let workspace = PathBuf::from(
        row.get("workspacePath")
            .or_else(|| row.get("workspace_path"))
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    // Built-in commands (upstream `opencode.command`): /init and
    // /review prompt templates with ${path} = workspace directory
    // and upstream append semantics for $ARGUMENTS.
    if name == "init" || name == "review" {
        let template = if name == "init" {
            include_str!("command_templates/initialize.txt")
        } else {
            include_str!("command_templates/review.txt")
        };
        let text = request
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let rendered = template.replace("${path}", &workspace.to_string_lossy());
        let rendered = if rendered.contains("$ARGUMENTS") {
            rendered.replace("$ARGUMENTS", text)
        } else if text.is_empty() {
            rendered.clone()
        } else {
            format!("{rendered}\n\n{text}")
        };
        let delivery = session_delivery(&request);
        return match admit_chat_input(&state, &session_id, None, delivery, &rendered).await {
            Ok(_) => StatusCode::NO_CONTENT.into_response(),
            Err(error) => bad_request(error).into_response(),
        };
    }
    // /automation command (upstream automation tool plugin): the
    // prompt template with $ARGUMENTS replaced by the trimmed input.
    if name == "automation" {
        let template = include_str!("command_templates/automation.txt");
        let text = request
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let rendered = template.replace("$ARGUMENTS", text);
        let delivery = session_delivery(&request);
        return match admit_chat_input(&state, &session_id, None, delivery, &rendered).await {
            Ok(_) => StatusCode::NO_CONTENT.into_response(),
            Err(error) => bad_request(error).into_response(),
        };
    }
    // MCP prompt commands (`<server>:<prompt>`, sanitized — upstream
    // command plugin): required-arg validation, then prompts/get
    // rendered to a prompt delivery.
    if let Some(manager) = stark_tools::McpManager::global()
        && name.contains(':')
    {
        let sanitize = |value: &str| -> String {
            value
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect()
        };
        let definitions = manager.prompt_definitions();
        let found = definitions.iter().find(|entry| {
            let server = entry.get("server").and_then(Value::as_str).unwrap_or("");
            let prompt = entry.get("name").and_then(Value::as_str).unwrap_or("");
            format!("{}:{}", sanitize(server), sanitize(prompt)) == name
        });
        if let Some(entry) = found {
            let server_name = entry
                .get("server")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let prompt_name = entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let declared: Vec<(String, bool)> = entry
                .get("arguments")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .map(|item| {
                            (
                                item.get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                item.get("required")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            let text = request.get("text").and_then(Value::as_str).unwrap_or("");
            let args = stark_tools::parse_command_arguments(text);
            let missing: Vec<&str> = declared
                .iter()
                .enumerate()
                .filter(|(index, (_, required))| *required && args.get(*index).is_none())
                .map(|(_, (arg_name, _))| arg_name.as_str())
                .collect();
            if !missing.is_empty() {
                let usage: Vec<String> = declared
                    .iter()
                    .map(|(arg_name, required)| {
                        if *required {
                            format!("<{arg_name}>")
                        } else {
                            format!("[{arg_name}]")
                        }
                    })
                    .collect();
                return bad_request(format!(
                    "/{name} needs {}. Usage: /{name} {}",
                    missing.join(", "),
                    usage.join(" ")
                ))
                .into_response();
            }
            let mut arguments = std::collections::BTreeMap::new();
            for (index, (arg_name, _)) in declared.iter().enumerate() {
                if let Some(value) = args.get(index) {
                    arguments.insert(arg_name.clone(), value.clone());
                }
            }
            let scope = row
                .get("agentKey")
                .or_else(|| row.get("agent_key"))
                .and_then(Value::as_str)
                .unwrap_or("agent")
                .to_string();
            let ctx = stark_tools::ToolContext::new(
                if workspace.as_os_str().is_empty() {
                    state.harness_root.clone()
                } else {
                    workspace.clone()
                },
                session_id.clone(),
                state.questions.clone(),
            )
            .with_harness_root(state.harness_root.clone())
            .with_scope(scope);
            return match manager
                .get_prompt_text(&server_name, &prompt_name, &arguments, &ctx)
                .await
            {
                Ok(rendered) => {
                    let delivery = session_delivery(&request);
                    match admit_chat_input(&state, &session_id, None, delivery, &rendered).await {
                        Ok(_) => StatusCode::NO_CONTENT.into_response(),
                        Err(error) => bad_request(error).into_response(),
                    }
                }
                Err(error) => bad_request(error).into_response(),
            };
        }
    }
    let mut template: Option<String> = None;
    for root in [
        workspace.join(".opencode").join("commands"),
        workspace.join(".opencode").join("command"),
        state.harness_root.join(".deep_agents").join("commands"),
    ] {
        let path = root.join(format!("{name}.md"));
        if let Ok(text) = tokio::fs::read_to_string(&path).await {
            template = Some(text);
            break;
        }
    }
    let Some(template) = template else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("Command not found: {name}")})),
        )
            .into_response();
    };
    // Strip optional frontmatter (--- ... ---) like upstream templates.
    let body = match template.strip_prefix("---\n") {
        Some(rest) => match rest.find("\n---") {
            Some(end) => rest[end + 4..].trim_start_matches('\n').to_string(),
            None => template.clone(),
        },
        None => template.clone(),
    };
    let text = request.get("text").and_then(Value::as_str).unwrap_or("");
    let mut rendered = body.replace("$ARGUMENTS", text);
    for (index, word) in text.split_whitespace().enumerate().take(9) {
        rendered = rendered.replace(&format!("${}", index + 1), word);
    }
    let delivery = session_delivery(&request);
    match admit_chat_input(&state, &session_id, None, delivery, &rendered).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => bad_request(error).into_response(),
    }
}

async fn session_skill_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let row = match session_row(&state, &session_id).await {
        Ok(row) => row,
        Err(response) => return response.into_response(),
    };
    let Some(skill_id) = request
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return bad_request("id is required".to_string()).into_response();
    };
    let resume = match request.get("resume") {
        None => true,
        Some(Value::Bool(value)) => *value,
        Some(_) => return bad_request("resume must be a boolean".to_string()).into_response(),
    };
    let workspace_path = row
        .get("workspacePath")
        .or_else(|| row.get("workspace_path"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let workspace = if workspace_path.is_empty() {
        state.harness_root.clone()
    } else {
        PathBuf::from(workspace_path)
    };
    let target = match canvas_target(&state, &row) {
        Ok(target) => target,
        Err(error) => return bad_request(error).into_response(),
    };
    let ctx = stark_tools::ToolContext::new(
        workspace.clone(),
        session_id.clone(),
        state.questions.clone(),
    )
    .with_harness_root(state.harness_root.clone())
    .with_workspace_id(target.workspace_id.clone())
    .with_scope(target.scope.clone());
    let resolved = match stark_tools::resolve_skill_invocation(&ctx, skill_id).await {
        Ok(resolved) => resolved,
        Err(stark_tools::SkillResolveError::NotFound) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": format!("Skill not found: {skill_id}")})),
            )
                .into_response();
        }
        Err(stark_tools::SkillResolveError::Load(message)) => {
            return (StatusCode::BAD_GATEWAY, Json(json!({"error": message}))).into_response();
        }
    };
    // Upstream publishes Skill.Activated at invocation for every
    // resume value; the projector appends the message in-band.
    // Stark records+emits here; resume only wakes execution via a
    // wake-only inbox row (no second record at delivery), so a
    // live run still does not reload mid-run history (marker in
    // record_delivered_message covers the legacy delivery path).
    let content = resolved.content.clone();
    if let Err(error) = record_rollout_event_msg(
        &state,
        &row,
        &session_id,
        stark_store::rollout::EventMsgPayload::Skill {
            skill: resolved.id.clone(),
            name: resolved.name.clone(),
            text: content.clone(),
        },
    )
    .await
    {
        return switch_record_error(error);
    }
    emit_session_event(
        &state,
        &session_id,
        ServerEvent::new(
            "session.skill.activated",
            json!({
                "sessionID": session_id,
                "id": resolved.id,
                "name": resolved.name,
                "text": content,
            }),
        ),
    );
    if resume {
        let wake_id = next_input_id();
        match state
            .store
            .admit_input_with_status(
                &session_id,
                &wake_id,
                "skill-wake",
                "queue",
                &content,
                &json!({}),
                None,
                "queued",
            )
            .await
        {
            Ok(true) => {
                let input = RunInput {
                    id: wake_id,
                    text: content.clone(),
                    images: Vec::new(),
                };
                if state.runs.follow_up(&session_id, input.clone()) {
                    state.runs.emit(
                        &session_id,
                        ServerEvent::new(
                            "inbox.enqueued",
                            json!({
                                "chat_id": session_id,
                                "inbox_id": input.id,
                                "delivery": "queue",
                            }),
                        ),
                    );
                } else {
                    // Upstream ignores resume errors (the activation
                    // already persisted); log only.
                    match spawn_follow_up_run_input(state.clone(), &target, input, Delivery::Queue)
                    {
                        crate::FollowUpOutcome::Rejected | crate::FollowUpOutcome::Stopped => {
                            tracing::warn!(
                                "skill activation recorded but wake run rejected for {session_id}"
                            );
                        }
                        _ => {}
                    }
                }
            }
            Ok(false) => {
                tracing::warn!("skill wake row conflict for {session_id}");
            }
            Err(error) => {
                tracing::warn!(
                    "skill activation recorded but wake admission failed for {session_id}: {error}"
                );
            }
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn session_synthetic_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let row = match session_row(&state, &session_id).await {
        Ok(row) => row,
        Err(response) => return response.into_response(),
    };
    let text = request.get("text").and_then(Value::as_str).unwrap_or("");
    if text.trim().is_empty() {
        return bad_request("text is required".to_string()).into_response();
    }
    let target = match canvas_target(&state, &row) {
        Ok(target) => target,
        Err(error) => return bad_request(error).into_response(),
    };
    let mut metadata = json!({});
    if let Some(description) = request.get("description") {
        metadata["description"] = description.clone();
    }
    if let Some(extra) = request.get("metadata") {
        metadata["metadata"] = extra.clone();
    }
    let input = RunInput {
        id: request
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(next_input_id),
        text: text.to_string(),
        images: Vec::new(),
    };
    let outcome = enqueue_follow_up(
        &state,
        &target,
        input.clone(),
        "synthetic",
        session_delivery(&request),
        metadata,
    )
    .await;
    match outcome {
        FollowUpOutcome::Rejected => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": format!("Synthetic input ID conflicts with an existing durable record: {}", input.id),
                "resource": input.id,
            })),
        )
            .into_response(),
        _ => Json(json!({
            "data": {
                "id": input.id,
                "sessionID": session_id,
                "type": "synthetic",
                "text": text,
            }
        }))
        .into_response(),
    }
}

async fn session_shell_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let row = match session_row(&state, &session_id).await {
        Ok(row) => row,
        Err(response) => return response.into_response(),
    };
    let command = request.get("command").and_then(Value::as_str).unwrap_or("");
    if command.trim().is_empty() {
        return bad_request("command is required".to_string()).into_response();
    }
    let workspace = PathBuf::from(
        row.get("workspacePath")
            .or_else(|| row.get("workspace_path"))
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    let env_pairs: Vec<(String, String)> = state
        .store
        .session_environment(&session_id)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
    let record = match state
        .shells
        .create(stark_tools::shell::CreateShellInput {
            command: command.to_string(),
            cwd: workspace,
            timeout_ms: 0,
            shell_program: None,
            compat: true,
            env_extra: env_pairs,
            metadata: json!({"sessionID": session_id, "background": true}),
            tool_call: None,
            session_id: Some(session_id.clone()),
            call_id: None,
            retain: false,
        })
        .await
    {
        Ok(record) => record,
        Err(error) => {
            // Upstream admits a synthetic start-failure notice
            // (recorded, not resumed) before returning 503.
            let message = error.to_string();
            let text = format!("User shell command failed to start:\n{command}\n\n{message}");
            let metadata = json!({"source": "shell", "state": "error"});
            if let Err(record_error) = record_rollout_event_msg(
                &state,
                &row,
                &session_id,
                stark_store::rollout::EventMsgPayload::Synthetic {
                    text: text.clone(),
                    description: Some(command.to_string()),
                    metadata: Some(metadata.clone()),
                },
            )
            .await
            {
                tracing::warn!(
                    "shell start-failure record failed for {session_id}: {record_error}"
                );
            }
            emit_session_event(
                &state,
                &session_id,
                ServerEvent::new(
                    "session.synthetic",
                    json!({
                        "sessionID": session_id,
                        "text": text,
                        "description": command,
                        "metadata": metadata,
                    }),
                ),
            );
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": message, "service": "shell"})),
            )
                .into_response();
        }
    };
    // Upstream publishes Started at creation and Ended at settle;
    // completion also lands as a synthetic notice (existing path).
    if let Err(error) = record_rollout_event_msg(
        &state,
        &row,
        &session_id,
        stark_store::rollout::EventMsgPayload::ShellStarted {
            shell_id: record.id.clone(),
            command: record.command.clone(),
            status: record.status.clone(),
            metadata: Some(json!({"background": true})),
            info: Some(record.to_info_json()),
        },
    )
    .await
    {
        tracing::warn!("shell started record failed for {session_id}: {error}");
    }
    emit_session_event(
        &state,
        &session_id,
        ServerEvent::new(
            "session.shell.started",
            json!({"sessionID": session_id, "shell": record.to_info_json()}),
        ),
    );
    // Deliver completion as a background-result notice (upstream shell
    // messages land in the session history when the command settles).
    let notify_state = state.clone();
    let notify_id = record.id.clone();
    let notify_command = record.command.clone();
    let notify_initial = record.clone();
    tokio::spawn(async move {
        // `result` waits, snapshots killed-on-NotFound with a
        // completion time, and captures the bounded notice text.
        // The Ended preview is the paged output (upstream
        // `shell.output` with a 1 MiB limit), not the elided capture.
        let outcome = notify_state.shells.result(&notify_initial, None).await;
        let (state_word, text) = match &outcome {
            Ok(resolved) => {
                let info = &resolved.info;
                let word = if info.status == "killed" {
                    "cancelled"
                } else if info.status == "exited" && info.exit == Some(0) {
                    "completed"
                } else {
                    "error"
                };
                let capture_text = resolved
                    .capture
                    .as_ref()
                    .map(|capture| capture.output.clone())
                    .unwrap_or_default();
                let page = notify_state
                    .shells
                    .output(&notify_id, 0, 1024 * 1024)
                    .await
                    .unwrap_or_else(|_| stark_tools::shell::ShellOutput::unavailable());
                match notify_state.store.get_chat(&session_id).await {
                    Ok(Some(chat)) => {
                        if let Err(error) = record_rollout_event_msg(
                            &notify_state,
                            &chat,
                            &session_id,
                            stark_store::rollout::EventMsgPayload::ShellEnded {
                                shell_id: notify_id.clone(),
                                status: info.status.clone(),
                                exit: info.exit,
                                output: Some(page.output.clone()),
                                truncated: page.truncated,
                                output_cursor: Some(page.cursor),
                                output_size: Some(page.size),
                                info: Some(info.to_info_json()),
                            },
                        )
                        .await
                        {
                            tracing::warn!("shell ended record failed for {session_id}: {error}");
                        }
                    }
                    Ok(None) => {
                        tracing::warn!("shell ended record skipped, session gone: {session_id}");
                    }
                    Err(error) => {
                        tracing::warn!(
                            "shell ended record skipped, chat lookup failed for {session_id}: {error}"
                        );
                    }
                }
                emit_session_event(
                    &notify_state,
                    &session_id,
                    ServerEvent::new(
                        "session.shell.ended",
                        json!({
                            "sessionID": session_id,
                            "shell": info.to_info_json(),
                            "output": page.to_json(),
                        }),
                    ),
                );
                (word, capture_text)
            }
            Err(error) => {
                tracing::warn!("shell settle failed for {notify_id}: {error}");
                ("error", String::new())
            }
        };
        let rendered = format!(
            "<background-result kind=\"shell\" id=\"{notify_id}\" state=\"{state_word}\" command=\"{}\">\n{text}\n</background-result>",
            notify_command.replace('"', "&quot;")
        );
        if let Ok(Some(chat)) = notify_state.store.get_chat(&session_id).await
            && let Ok(target) = canvas_target(&notify_state, &chat)
        {
            let _ = enqueue_follow_up(
                &notify_state,
                &target,
                RunInput {
                    id: format!("shell-{notify_id}"),
                    text: rendered,
                    images: Vec::new(),
                },
                "notice",
                Delivery::Queue,
                json!({"kind": "shell", "shell_id": notify_id}),
            )
            .await;
        }
    });
    StatusCode::NO_CONTENT.into_response()
}

async fn session_background_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
) -> Response {
    if session_row(&state, &session_id).await.is_err() {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    // Upstream `session.background` (`Job.backgroundAll`): move active
    // foreground backgroundable tools into background observation; idle
    // requests are a no-op. Stark flags the session's running shell /
    // codemode jobs in the registry — the foreground waits poll the
    // flag and detach (shell: ds_shell race; codemode: execute select).
    let registry = stark_tools::job_registry::JobRegistry::for_root(state.harness_root.clone());
    registry.mark_session_backgrounded(
        &session_id,
        &[
            stark_tools::job_registry::JobKind::Shell,
            stark_tools::job_registry::JobKind::Codemode,
        ],
    );
    StatusCode::NO_CONTENT.into_response()
}

async fn session_instruction_entries_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
) -> Response {
    if session_row(&state, &session_id).await.is_err() {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    match state
        .store
        .list_instruction_entries(&session_id, false)
        .await
    {
        Ok(rows) => Json(json!({
            "data": rows
                .into_iter()
                .filter(|row| !row.removed)
                .map(|row| json!({"key": row.key, "value": row.value}))
                .collect::<Vec<_>>()
        }))
        .into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

async fn session_instruction_entry_put_handler(
    State(state): State<ServerState>,
    Path((session_id, key)): Path<(String, String)>,
    Json(request): Json<Value>,
) -> Response {
    if session_row(&state, &session_id).await.is_err() {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    let valid_key = !key.is_empty()
        && key
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'));
    if !valid_key {
        return bad_request(format!("invalid instruction entry key: {key}")).into_response();
    }
    let Some(value) = request.get("value") else {
        return bad_request("value is required".to_string()).into_response();
    };
    let now = chrono::Utc::now().timestamp_millis();
    match state
        .store
        .put_instruction_entry(&session_id, &key, value, now)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(stark_store::StoreError::Invalid(message)) => (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({
                "error": message,
                "actualBytes": serde_json::to_string(value).map(|text| text.len()).unwrap_or(0),
                "maxBytes": stark_store::INSTRUCTION_ENTRY_MAX_BYTES,
            })),
        )
            .into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

async fn session_instruction_entry_remove_handler(
    State(state): State<ServerState>,
    Path((session_id, key)): Path<(String, String)>,
) -> Response {
    if session_row(&state, &session_id).await.is_err() {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    let now = chrono::Utc::now().timestamp_millis();
    match state
        .store
        .remove_instruction_entry(&session_id, &key, now)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

/// Upstream `job.list` (experimental): durable background jobs with
/// kind/status/session/descendants filters.
async fn job_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<JobListQuery>,
) -> Response {
    use stark_tools::job_registry::{JobFilter, JobKind, JobRegistry, JobStatus};
    if let Some(session_id) = &query.session_id
        && state
            .store
            .chat_mode(session_id)
            .await
            .ok()
            .flatten()
            .is_none()
    {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("session not found: {session_id}")})),
        )
            .into_response();
    }
    let registry = JobRegistry::for_root(state.harness_root.clone());
    refresh_job_statuses(&state, &registry).await;
    // Parent chain for the descendants filter: chat -> parent chat.
    let mut parents: std::collections::HashMap<String, String> = Default::default();
    if query.descendants.as_deref() == Some("true")
        && let Ok(store) = AgentStore::open(&state.harness_root).await
        && let Ok(agents) = store.list(None).await
    {
        let chat_by_agent: std::collections::HashMap<&str, &str> = agents
            .iter()
            .map(|agent| (agent.id.as_str(), agent.chat_id.as_str()))
            .collect();
        for agent in &agents {
            if let Some(parent_id) = &agent.parent_id
                && let Some(parent_chat) = chat_by_agent.get(parent_id.as_str())
            {
                parents.insert(agent.chat_id.clone(), parent_chat.to_string());
            }
        }
    }
    let parent_of = |id: &str| parents.get(id).cloned();
    let filter = JobFilter {
        session_id: query.session_id.clone(),
        kind: query.kind.as_deref().and_then(JobKind::parse),
        status: query.status.as_deref().and_then(JobStatus::parse),
        descendants: query.descendants.as_deref() == Some("true"),
    };
    let data = registry.list(&filter, &parent_of);
    Json(json!({"data": data})).into_response()
}

/// Upstream `job.cancel` (experimental): cancelling a finished or
/// unknown job does nothing (204 either way).
async fn job_cancel_handler(State(state): State<ServerState>, Path(id): Path<String>) -> Response {
    use stark_tools::job_registry::{JobKind, JobRegistry, JobStatus};
    let registry = JobRegistry::for_root(state.harness_root.clone());
    let Some(info) = registry.get(&id) else {
        return StatusCode::NO_CONTENT.into_response();
    };
    match info.kind {
        JobKind::Shell => {
            let shell_id = info.shell_id.clone().unwrap_or_else(|| id.clone());
            let _ = state.shells.stop(&shell_id, "killed").await;
            registry.update(&id, JobStatus::Cancelled, None, None);
        }
        JobKind::Codemode => {
            let manager =
                stark_tools::WorkerManager::for_chat(&state.harness_root, &info.session_id);
            if !manager.cancel(&id).await {
                registry.update(&id, JobStatus::Cancelled, None, None);
            }
        }
        JobKind::Subagent => {
            if let Some(child) = info.child_session_id.as_deref()
                && let Ok(store) = AgentStore::open(&state.harness_root).await
                && let Ok(Some(agent)) = store.by_chat(child).await
            {
                stark_core::cancel_agent_run(&agent.id);
                let _ = store.set_status(&agent.id, "cancelled", false).await;
            }
            registry.update(&id, JobStatus::Cancelled, None, None);
        }
        JobKind::Image | JobKind::Video => {
            registry.update(&id, JobStatus::Cancelled, None, None);
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Debug, Deserialize, Default)]
struct AgentMessageRequest {
    #[serde(default)]
    message: String,
    #[serde(default)]
    delivery: String,
}

async fn agent_message_handler(
    State(state): State<ServerState>,
    Path(agent_id): Path<String>,
    Json(request): Json<AgentMessageRequest>,
) -> Json<Value> {
    if request.message.trim().is_empty() {
        return Json(json!({"error": "message is required"}));
    }
    let Ok(store) = AgentStore::open(&state.harness_root).await else {
        return Json(json!({"error": "agent store unavailable"}));
    };
    let Ok(Some(agent)) = store.get(&agent_id).await else {
        return Json(json!({"error": "agent not found"}));
    };
    let body = request.message.trim().to_string();
    // Running agents get steered immediately; idle agents get a trigger.
    if state.runs.is_running(&agent.chat_id) {
        let id = store
            .enqueue(
                Some(&agent.id),
                &agent.id,
                "message",
                &body,
                "queue",
                json!({"from": "ui"}),
            )
            .await
            .unwrap_or_default();
        let steered = state.runs.steer(
            &agent.chat_id,
            RunInput {
                id: id.clone(),
                text: body.clone(),
                images: Vec::new(),
            },
        );
        if steered && !id.is_empty() {
            let _ = store.consume_message(&id).await;
        }
        return Json(json!({"ok": true, "steered": steered, "status": agent.status}));
    }
    let id = match store
        .enqueue(
            Some(&agent.id),
            &agent.id,
            "message",
            &body,
            if request.delivery == "queue" {
                "queue"
            } else {
                "trigger"
            },
            json!({"from": "ui"}),
        )
        .await
    {
        Ok(id) => id,
        Err(error) => return Json(json!({"error": error.to_string()})),
    };
    let _ = store.wake(&agent.id).await;
    Json(json!({"ok": true, "steered": false, "messageId": id}))
}

async fn agent_diff_handler(
    State(state): State<ServerState>,
    Path(agent_id): Path<String>,
) -> Json<Value> {
    let Ok(store) = AgentStore::open(&state.harness_root).await else {
        return Json(json!({"error": "agent store unavailable"}));
    };
    let Ok(Some(agent)) = store.get(&agent_id).await else {
        return Json(json!({"error": "agent not found"}));
    };
    if agent.worktree_path.trim().is_empty() || agent.worktree_branch.trim().is_empty() {
        return Json(json!({
            "agent": agent.to_json(),
            "diff": Value::Null,
            "note": "agent has no worktree",
        }));
    }
    let path = std::path::PathBuf::from(&agent.worktree_path);
    let diff =
        stark_core::worktree::diff(&path, &agent.worktree_base).unwrap_or_else(|_| json!({}));
    let _ = store
        .set_worktree_state(&agent.id, &agent.worktree_state, &diff, "")
        .await;
    Json(json!({"agent": agent.to_json(), "diff": diff}))
}

async fn agent_merge_handler(
    State(state): State<ServerState>,
    Path(agent_id): Path<String>,
) -> Json<Value> {
    let Ok(store) = AgentStore::open(&state.harness_root).await else {
        return Json(json!({"error": "agent store unavailable"}));
    };
    let Ok(Some(agent)) = store.get(&agent_id).await else {
        return Json(json!({"error": "agent not found"}));
    };
    if matches!(agent.status.as_str(), "running" | "queued") {
        return Json(json!({"error": "agent is still running; cancel or wait first"}));
    }
    if agent.worktree_path.trim().is_empty() {
        return Json(json!({"error": "agent has no worktree to merge"}));
    }
    let info = stark_core::worktree::WorktreeInfo {
        path: std::path::PathBuf::from(&agent.worktree_path),
        branch: agent.worktree_branch.clone(),
        base: agent.worktree_base.clone(),
        repo_root: std::path::PathBuf::from(&agent.repo_root),
        subdir: std::path::PathBuf::from(&agent.workspace_subdir),
    };
    match stark_core::worktree::merge(&info) {
        Ok(outcome) => {
            let _ = store
                .set_worktree_state(&agent.id, "merged", &json!({}), "")
                .await;
            Json(json!({"ok": true, "result": outcome}))
        }
        Err(error) => {
            let _ = store
                .set_worktree_state(&agent.id, "active", &json!({}), &error)
                .await;
            Json(json!({"error": error}))
        }
    }
}

async fn agent_discard_handler(
    State(state): State<ServerState>,
    Path(agent_id): Path<String>,
) -> Json<Value> {
    let Ok(store) = AgentStore::open(&state.harness_root).await else {
        return Json(json!({"error": "agent store unavailable"}));
    };
    let Ok(Some(agent)) = store.get(&agent_id).await else {
        return Json(json!({"error": "agent not found"}));
    };
    stark_core::cancel_agent_run(&agent.id);
    let _ = store.set_status(&agent.id, "cancelled", false).await;
    if agent.worktree_path.trim().is_empty() {
        return Json(json!({"ok": true, "discarded": false}));
    }
    let repo = if agent.repo_root.trim().is_empty() {
        std::path::PathBuf::from(&agent.worktree_path)
    } else {
        std::path::PathBuf::from(&agent.repo_root)
    };
    match stark_core::worktree::discard(
        &repo,
        &std::path::PathBuf::from(&agent.worktree_path),
        &agent.worktree_branch,
    ) {
        Ok(outcome) => {
            let _ = store
                .set_worktree_state(&agent.id, "discarded", &json!({}), "")
                .await;
            Json(json!({"ok": true, "result": outcome}))
        }
        Err(error) => Json(json!({"error": error})),
    }
}

async fn pending_handler(State(state): State<ServerState>) -> Json<Value> {
    Json(json!({"batches": state.questions.pending_batches()}))
}

/// Upstream `mcp.resource.catalog` (`GET /api/mcp/resource`): the
/// catalog across connected servers, raw (the model tool filters
/// `ui://` app views; the HTTP catalog does not).
async fn mcp_resource_catalog_handler() -> Json<Value> {
    let catalog = stark_tools::McpManager::global()
        .map(|manager| manager.resource_catalog())
        .unwrap_or_else(|| json!({"resources": [], "templates": []}));
    Json(json!({"data": catalog}))
}

// ---------------------------------------------------------------------------
// Integrations + credentials (upstream integration/credential groups;
// Stark envelope is `{data}` instead of Location.response — documented
// divergence in docs/chat-event-contract.md).

async fn integration_list_handler(State(state): State<ServerState>) -> Json<Value> {
    let data = stark_core::integrations::list_integrations(&state.store, &state.harness_root).await;
    Json(json!({"data": data}))
}

async fn integration_get_handler(
    State(state): State<ServerState>,
    Path(integration_id): Path<String>,
) -> Response {
    match stark_core::integrations::get_integration(
        &state.store,
        &state.harness_root,
        &integration_id,
    )
    .await
    {
        Some(info) => Json(json!({"data": info})).into_response(),
        None => not_found(format!("integration not found: {integration_id}")).into_response(),
    }
}

async fn integration_wellknown_add_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    let url = request.get("url").and_then(Value::as_str).unwrap_or("");
    if url.trim().is_empty() {
        return bad_request("url is required".to_string()).into_response();
    }
    match stark_core::integrations::wellknown_add(&state.harness_root, url).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => bad_request(error).into_response(),
    }
}

async fn integration_connect_key_handler(
    State(state): State<ServerState>,
    Path(integration_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let Some(info) = stark_core::integrations::get_integration(
        &state.store,
        &state.harness_root,
        &integration_id,
    )
    .await
    else {
        return not_found(format!("integration not found: {integration_id}")).into_response();
    };
    let key = request.get("key").and_then(Value::as_str).unwrap_or("");
    if key.is_empty() {
        return bad_request("key is required".to_string()).into_response();
    }
    let label = request
        .get("label")
        .and_then(Value::as_str)
        .filter(|label| !label.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            info.get("name")
                .and_then(Value::as_str)
                .unwrap_or(&integration_id)
                .to_string()
        });
    let id = stark_core::integrations::new_credential_id();
    match state
        .store
        .credential_create(
            &id,
            &integration_id,
            &label,
            &json!({"type": "key", "key": key}),
            true,
        )
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

async fn integration_connect_external_handler(
    State(state): State<ServerState>,
    Path(integration_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let Some(info) = stark_core::integrations::get_integration(
        &state.store,
        &state.harness_root,
        &integration_id,
    )
    .await
    else {
        return not_found(format!("integration not found: {integration_id}")).into_response();
    };
    let method_id = request
        .get("methodID")
        .and_then(Value::as_str)
        .unwrap_or("");
    if method_id.is_empty() {
        return bad_request("methodID is required".to_string()).into_response();
    }
    let label = request
        .get("label")
        .and_then(Value::as_str)
        .filter(|label| !label.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            info.get("name")
                .and_then(Value::as_str)
                .unwrap_or(&integration_id)
                .to_string()
        });
    let id = stark_core::integrations::new_credential_id();
    match state
        .store
        .credential_create(
            &id,
            &integration_id,
            &label,
            &json!({"type": "external", "methodID": method_id}),
            true,
        )
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

async fn integration_oauth_connect_handler(
    State(state): State<ServerState>,
    Path(integration_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let label = request
        .get("label")
        .and_then(Value::as_str)
        .map(str::to_string);
    // Console device sign-in (upstream `opencode` integration, `device`
    // method): POST {device}/auth/device/code then poll in background.
    if integration_id == stark_core::console::INTEGRATION_ID {
        let method_id = request
            .get("methodID")
            .and_then(Value::as_str)
            .unwrap_or(stark_core::console::DEVICE_METHOD_ID);
        if method_id != stark_core::console::DEVICE_METHOD_ID {
            return bad_request(format!("method not found: {integration_id}/{method_id}"))
                .into_response();
        }
        let answer = request.get("answer").cloned();
        return match stark_core::console::begin_device_attempt(&state.store, answer.as_ref(), label)
            .await
        {
            Ok(attempt) => Json(json!({"data": attempt})).into_response(),
            Err(error) => bad_request(error).into_response(),
        };
    }
    let Some(manager) = stark_tools::McpManager::global() else {
        return bad_request("MCP manager is not initialized".to_string()).into_response();
    };
    match manager.begin_oauth_attempt(&integration_id, label).await {
        Ok(attempt) => Json(json!({"data": attempt})).into_response(),
        Err(error) => {
            if error.starts_with("integration not found") {
                not_found(error).into_response()
            } else {
                bad_request(error).into_response()
            }
        }
    }
}

async fn integration_oauth_status_handler(
    Path((integration_id, attempt_id)): Path<(String, String)>,
) -> Response {
    if integration_id == stark_core::console::INTEGRATION_ID {
        return match stark_core::console::device_attempt_status(&attempt_id) {
            Some(status) => Json(json!({"data": status})).into_response(),
            None => not_found(format!("attempt not found: {attempt_id}")).into_response(),
        };
    }
    let Some(manager) = stark_tools::McpManager::global() else {
        return not_found(format!("attempt not found: {attempt_id}")).into_response();
    };
    match manager.oauth_attempt_status(&integration_id, &attempt_id) {
        Some(status) => Json(json!({"data": status})).into_response(),
        None => not_found(format!("attempt not found: {attempt_id}")).into_response(),
    }
}

async fn integration_oauth_complete_handler(
    Path((integration_id, attempt_id)): Path<(String, String)>,
    Json(request): Json<Value>,
) -> Response {
    // Device attempts are automatic (mode "auto", no paste): complete
    // is a no-op acknowledgement; status carries the outcome.
    if integration_id == stark_core::console::INTEGRATION_ID {
        return StatusCode::NO_CONTENT.into_response();
    }
    let Some(manager) = stark_tools::McpManager::global() else {
        return not_found(format!("attempt not found: {attempt_id}")).into_response();
    };
    if let Some(code) = request.get("code").and_then(Value::as_str) {
        match manager.complete_oauth_attempt(&integration_id, &attempt_id, code) {
            Ok(()) => {}
            Err(error) => {
                if error.starts_with("attempt not found") {
                    return not_found(error).into_response();
                }
                return bad_request(error).into_response();
            }
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn integration_oauth_cancel_handler(
    Path((integration_id, attempt_id)): Path<(String, String)>,
) -> Response {
    if integration_id == stark_core::console::INTEGRATION_ID {
        stark_core::console::cancel_device_attempt(&attempt_id);
        return StatusCode::NO_CONTENT.into_response();
    }
    if let Some(manager) = stark_tools::McpManager::global() {
        manager.cancel_oauth_attempt(&integration_id, &attempt_id);
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn websearch_providers_handler(State(state): State<ServerState>) -> Response {
    let _ = &state;
    Json(json!({"data": stark_store::websearch::providers()})).into_response()
}

async fn websearch_query_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    let query = request.get("query").and_then(Value::as_str).unwrap_or("");
    if query.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"_tag": "InvalidRequestError", "message": "query is required"})),
        )
            .into_response();
    }
    let provider = request.get("providerID").and_then(Value::as_str);
    match stark_store::websearch::query(&state.store, query, provider, None).await {
        Ok((provider_id, results)) => Json(json!({
            "data": {
                "providerID": provider_id,
                "results": results.iter().map(|hit| hit.json()).collect::<Vec<_>>(),
            }
        }))
        .into_response(),
        Err(error) => {
            let unavailable = error.status == Some(503)
                || error.message.contains("not connected")
                || error.message.contains("timed out");
            let message = error.message.clone();
            if unavailable || error.provider_id.is_none() {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"_tag": "ServiceUnavailableError", "message": message})),
                )
                    .into_response()
            } else {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"_tag": "InvalidRequestError", "message": message})),
                )
                    .into_response()
            }
        }
    }
}

async fn usage_limits_handler(State(state): State<ServerState>) -> Response {
    match stark_core::console::usage_limits(&state.store).await {
        Ok(info) => Json(json!({"data": info})).into_response(),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": error})),
        )
            .into_response(),
    }
}

async fn integration_command_connect_handler(
    State(state): State<ServerState>,
    Path(integration_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let method_id = request
        .get("methodID")
        .and_then(Value::as_str)
        .unwrap_or("");
    let label = request
        .get("label")
        .and_then(Value::as_str)
        .map(str::to_string);
    match stark_core::integrations::begin_command_attempt(
        &state.store,
        &state.harness_root,
        &integration_id,
        method_id,
        label,
    )
    .await
    {
        Ok(attempt) => Json(json!({"data": attempt})).into_response(),
        Err(error) => bad_request(error).into_response(),
    }
}

async fn integration_command_status_handler(
    Path((integration_id, attempt_id)): Path<(String, String)>,
) -> Response {
    match stark_core::integrations::command_attempt_status(&integration_id, &attempt_id) {
        Some(status) => Json(json!({"data": status})).into_response(),
        None => not_found(format!("attempt not found: {attempt_id}")).into_response(),
    }
}

async fn integration_command_cancel_handler(
    Path((integration_id, attempt_id)): Path<(String, String)>,
) -> Response {
    stark_core::integrations::cancel_command_attempt(&integration_id, &attempt_id);
    StatusCode::NO_CONTENT.into_response()
}

async fn credential_list_handler(State(state): State<ServerState>) -> Json<Value> {
    Json(json!({"data": stark_core::integrations::credential_list_json(&state.store).await}))
}

async fn credential_create_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    let integration_id = request
        .get("integrationID")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(value) = request.get("value").cloned() else {
        return bad_request("value is required".to_string()).into_response();
    };
    if stark_core::integrations::get_integration(&state.store, &state.harness_root, integration_id)
        .await
        .is_none()
    {
        return not_found(format!("integration not found: {integration_id}")).into_response();
    }
    let id = request
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .unwrap_or_else(stark_core::integrations::new_credential_id);
    let label = request.get("label").and_then(Value::as_str).unwrap_or("");
    let activate = request
        .get("activate")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    match state
        .store
        .credential_create(&id, integration_id, label, &value, activate)
        .await
    {
        Ok(()) => match state.store.credential_get(&id).await {
            Ok(Some(record)) => {
                Json(json!({"data": stark_core::integrations::credential_entry_json(&record)}))
                    .into_response()
            }
            _ => bad_request("credential was not stored".to_string()).into_response(),
        },
        Err(error) => {
            let message = error.to_string();
            if message.contains("conflict:") {
                (StatusCode::CONFLICT, Json(json!({"error": message}))).into_response()
            } else {
                bad_request(message).into_response()
            }
        }
    }
}

async fn credential_update_handler(
    State(state): State<ServerState>,
    Path(credential_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let label = request.get("label").and_then(Value::as_str).unwrap_or("");
    match state
        .store
        .credential_update_label(&credential_id, label)
        .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => not_found(format!("credential not found: {credential_id}")).into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

async fn credential_activate_handler(
    State(state): State<ServerState>,
    Path(credential_id): Path<String>,
) -> Response {
    match state.store.credential_activate(&credential_id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => not_found(format!("credential not found: {credential_id}")).into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

async fn credential_remove_handler(
    State(state): State<ServerState>,
    Path(credential_id): Path<String>,
) -> Response {
    match state.store.credential_remove(&credential_id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => not_found(format!("credential not found: {credential_id}")).into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Environment secrets (upstream experimental secret group; requires the
// `env_secrets` flag, 403 otherwise — upstream handler semantics).

fn env_secrets_disabled() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": "Environment secrets are disabled; enable experimental.env_secrets."
        })),
    )
        .into_response()
}

fn env_secret_invalid(error: &stark_store::env_secrets::InvalidEnvSecret) -> Response {
    let mut body = json!({"error": error.message, "kind": "env_secret_invalid"});
    if let Some(field) = &error.field {
        body["field"] = json!(field);
    }
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

fn env_secret_error(error: stark_store::env_secrets::EnvSecretError) -> Response {
    match &error {
        stark_store::env_secrets::EnvSecretError::Invalid(invalid) => env_secret_invalid(invalid),
        stark_store::env_secrets::EnvSecretError::Store(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": error.to_string()})),
        )
            .into_response(),
    }
}

async fn env_secret_list_handler(
    State(state): State<ServerState>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if !stark_config::flags::enabled("env_secrets") {
        return env_secrets_disabled();
    }
    let scope = params.get("scope").map(String::as_str);
    if let Some(scope) = scope
        && !matches!(scope, "global" | "project")
    {
        return bad_request("scope must be global or project".to_string()).into_response();
    }
    match state
        .store
        .env_secret_list(params.get("projectID").map(String::as_str), scope)
        .await
    {
        Ok(rows) => Json(json!({
            "data": rows.iter().map(|row| row.summary_json()).collect::<Vec<_>>()
        }))
        .into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

async fn env_secret_set_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    if !stark_config::flags::enabled("env_secrets") {
        return env_secrets_disabled();
    }
    let name = request.get("name").and_then(Value::as_str).unwrap_or("");
    let value = request.get("value").and_then(Value::as_str).unwrap_or("");
    let scope = request.get("scope").and_then(Value::as_str).unwrap_or("");
    let project_id = request
        .get("projectID")
        .and_then(Value::as_str)
        .filter(|project| !project.is_empty());
    match state
        .store
        .env_secret_set(name, value, scope, project_id)
        .await
    {
        Ok(record) => Json(json!({"data": record.summary_json()})).into_response(),
        Err(error) => env_secret_error(error),
    }
}

async fn env_secret_remove_handler(
    State(state): State<ServerState>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if !stark_config::flags::enabled("env_secrets") {
        return env_secrets_disabled();
    }
    let name = params.get("name").map(String::as_str).unwrap_or("");
    let scope = params.get("scope").map(String::as_str).unwrap_or("");
    let project_id = params
        .get("projectID")
        .map(String::as_str)
        .filter(|project| !project.is_empty());
    match state.store.env_secret_remove(name, scope, project_id).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => env_secret_error(error),
    }
}

/// Minimal RunContext for server-hosted watch tools (they only
/// need chat identity + store).
async fn watch_run_context(state: &ServerState, chat_id: &str) -> stark_core::RunContext {
    let row = state.store.get_chat(chat_id).await.ok().flatten();
    let workspace = row
        .as_ref()
        .and_then(|row| {
            row.get("workspacePath")
                .or_else(|| row.get("workspace_path"))
        })
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| state.harness_root.clone());
    let (tx, _) = tokio::sync::broadcast::channel(4);
    stark_core::RunContext {
        group: None,
        chat_id: chat_id.to_string(),
        workspace_id: row
            .as_ref()
            .and_then(|row| row.get("workspaceId").or_else(|| row.get("workspace_id")))
            .and_then(Value::as_str)
            .unwrap_or("ws-harness")
            .to_string(),
        workspace,
        role: None,
        scope: row
            .as_ref()
            .and_then(|row| row.get("agentKey").or_else(|| row.get("agent_key")))
            .and_then(Value::as_str)
            .unwrap_or("agent")
            .to_string(),
        depth: 0,
        file_access: stark_core::FileAccess::Write,
        model: row
            .as_ref()
            .and_then(|row| row.get("model"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        temperature: 0.0,
        images: Vec::new(),
        provider: state.provider.clone(),
        store: state.store.clone(),
        questions: state.questions.clone(),
        tx,
        latest: Arc::new(Mutex::new(None)),
        steering: Arc::new(Mutex::new(std::collections::VecDeque::new())),
        follow_up: Arc::new(Mutex::new(std::collections::VecDeque::new())),
        checkpoint: None,
        cancel: tokio_util::sync::CancellationToken::new(),
        config: None,
        on_job_done: None,
        permission_asker: Some(state.permissions.clone()),
    }
}

/// Broker approval for MCP App calls/reads (upstream permission
/// assert): Approve/Deny question attributed to the session.
async fn mcp_app_approve(
    state: &ServerState,
    ctx: &stark_tools::ToolContext,
    prompt: String,
) -> bool {
    if stark_sandbox::SandboxProfile::from_env(&ctx.workspace).approval
        == stark_sandbox::ApprovalPolicy::Never
    {
        return false;
    }
    if ctx.depth > 0 {
        return false;
    }
    let question = json!({
        "id": "mcp-app-approval",
        "question": prompt,
        "options": ["Approve", "Deny"],
    });
    match state.questions.ask(&ctx.chat_id, vec![question], 180).await {
        Ok(answers) => answers.iter().any(|answer| {
            answer
                .get("selected")
                .and_then(Value::as_array)
                .is_some_and(|selected| {
                    selected.iter().any(|item| {
                        item.as_str()
                            .is_some_and(|v| v.eq_ignore_ascii_case("Approve"))
                    })
                })
        }),
        Err(_) => false,
    }
}

#[allow(clippy::result_large_err)]
async fn mcp_app_context(
    state: &ServerState,
    session_id: &str,
) -> Result<stark_tools::ToolContext, Response> {
    let chat = match state.store.get_chat(session_id).await.ok().flatten() {
        Some(chat) => chat,
        None => {
            return Err(not_found(format!("session not found: {session_id}")).into_response());
        }
    };
    let workspace = PathBuf::from(
        chat.get("workspacePath")
            .or_else(|| chat.get("workspace_path"))
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    let scope = chat
        .get("agentKey")
        .or_else(|| chat.get("agent_key"))
        .and_then(Value::as_str)
        .unwrap_or("agent")
        .to_string();
    let model = chat
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Ok(stark_tools::ToolContext::new(
        if workspace.as_os_str().is_empty() {
            state.harness_root.clone()
        } else {
            workspace
        },
        session_id.to_string(),
        state.questions.clone(),
    )
    .with_harness_root(state.harness_root.clone())
    .with_scope(scope)
    .with_model(model))
}

fn mcp_apps_disabled() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({"error": "mcp_apps is not enabled"})),
    )
        .into_response()
}

async fn mcp_app_resource_handler(
    State(state): State<ServerState>,
    Path(server): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    if !stark_config::flags::enabled("mcp_apps") {
        return mcp_apps_disabled();
    }
    let session_id = request
        .get("sessionID")
        .and_then(Value::as_str)
        .unwrap_or("");
    if session_id.is_empty() {
        return bad_request("sessionID is required".to_string()).into_response();
    }
    let uri = request.get("uri").and_then(Value::as_str).unwrap_or("");
    if uri.is_empty() {
        return bad_request("uri is required".to_string()).into_response();
    }
    let ctx = match mcp_app_context(&state, session_id).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    let Some(manager) = stark_tools::McpManager::global() else {
        return not_found(format!("MCP server not found: {server}")).into_response();
    };
    if !uri.starts_with("ui://")
        && !mcp_app_approve(
            &state,
            &ctx,
            format!("Allow the MCP App to read resource {server}:{uri}?"),
        )
        .await
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "the user declined the request"})),
        )
            .into_response();
    }
    match manager.read_resource(&server, uri, &ctx).await {
        Ok(content) => Json(json!({"data": content})).into_response(),
        Err(error) => {
            if error.starts_with("unknown MCP server") {
                not_found(error).into_response()
            } else {
                bad_request(error).into_response()
            }
        }
    }
}

async fn mcp_app_call_handler(
    State(state): State<ServerState>,
    Path(server): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    if !stark_config::flags::enabled("mcp_apps") {
        return mcp_apps_disabled();
    }
    let session_id = request
        .get("sessionID")
        .and_then(Value::as_str)
        .unwrap_or("");
    if session_id.is_empty() {
        return bad_request("sessionID is required".to_string()).into_response();
    }
    let tool_name = request.get("name").and_then(Value::as_str).unwrap_or("");
    if tool_name.is_empty() {
        return bad_request("name is required".to_string()).into_response();
    }
    let ctx = match mcp_app_context(&state, session_id).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    let Some(manager) = stark_tools::McpManager::global() else {
        return not_found(format!("MCP server not found: {server}")).into_response();
    };
    let Some(raw_tool) = manager.app_callable_tool(&server, tool_name) else {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": format!("tool '{tool_name}' is not callable by an MCP App")})),
        )
            .into_response();
    };
    let (_, visibility) = stark_tools::app_view(&raw_tool);
    if !visibility.iter().any(|v| v == "app") {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": format!("tool '{tool_name}' is not callable by an MCP App")})),
        )
            .into_response();
    }
    let arguments = request
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !mcp_app_approve(
        &state,
        &ctx,
        format!(
            "Allow the MCP App to call {server}/{tool_name} with {}?",
            arguments.to_string().chars().take(400).collect::<String>()
        ),
    )
    .await
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "the user declined the request"})),
        )
            .into_response();
    }
    match manager
        .call_for_app(&server, tool_name, arguments, &ctx)
        .await
    {
        Ok(result) => {
            let mut out = json!({
                "isError": result.get("isError").and_then(Value::as_bool).unwrap_or(false),
                "content": result.get("content").cloned().unwrap_or_else(|| json!([])),
            });
            if let Some(structured) = result.get("structuredContent") {
                out["structuredContent"] = structured.clone();
            }
            if let Some(meta) = result.get("_meta") {
                out["_meta"] = meta.clone();
            }
            Json(json!({"data": out})).into_response()
        }
        Err(error) => bad_request(error).into_response(),
    }
}

async fn mcp_servers_handler() -> Json<Value> {
    let servers = stark_tools::McpManager::global()
        .map(|manager| manager.status_snapshot())
        .unwrap_or_default();
    Json(json!({"servers": servers}))
}

async fn mcp_upsert_handler(Path(server_name): Path<String>, Json(body): Json<Value>) -> Response {
    let config = match serde_json::from_value::<stark_tools::McpServerConfig>(body) {
        Ok(config) => config,
        Err(error) => return mcp_error(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let Some(manager) = stark_tools::McpManager::global() else {
        return mcp_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "MCP manager is not initialized",
        );
    };
    match manager.upsert_server(&server_name, config).await {
        Ok(servers) => Json(json!({"servers": servers})).into_response(),
        Err(error) => mcp_error(StatusCode::BAD_REQUEST, &error),
    }
}

async fn mcp_delete_handler(Path(server_name): Path<String>) -> Response {
    let Some(manager) = stark_tools::McpManager::global() else {
        return mcp_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "MCP manager is not initialized",
        );
    };
    match manager.remove_server(&server_name).await {
        Ok(servers) => Json(json!({"servers": servers})).into_response(),
        Err(error) => mcp_error(StatusCode::BAD_REQUEST, &error),
    }
}

async fn mcp_restart_handler(Path(server_name): Path<String>) -> Response {
    let Some(manager) = stark_tools::McpManager::global() else {
        return mcp_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "MCP manager is not initialized",
        );
    };
    match manager.restart_server(&server_name).await {
        Ok(servers) => Json(json!({"servers": servers})).into_response(),
        Err(error) => mcp_error(StatusCode::NOT_FOUND, &error),
    }
}

async fn mcp_connect_handler(Path(server_name): Path<String>) -> Response {
    let Some(manager) = stark_tools::McpManager::global() else {
        return mcp_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "MCP manager is not initialized",
        );
    };
    match manager.connect_server_runtime(&server_name).await {
        Ok(servers) => Json(json!({"servers": servers})).into_response(),
        Err(error) => mcp_error(StatusCode::NOT_FOUND, &error),
    }
}

async fn mcp_disconnect_handler(Path(server_name): Path<String>) -> Response {
    let Some(manager) = stark_tools::McpManager::global() else {
        return mcp_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "MCP manager is not initialized",
        );
    };
    match manager.disconnect_server_runtime(&server_name).await {
        Ok(servers) => Json(json!({"servers": servers})).into_response(),
        Err(error) => mcp_error(StatusCode::NOT_FOUND, &error),
    }
}

fn mcp_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

#[derive(Debug, Deserialize)]
struct AnswerRequest {
    batch_id: String,
    #[serde(default)]
    answers: Vec<Value>,
}

async fn answer_handler(
    State(state): State<ServerState>,
    Json(request): Json<AnswerRequest>,
) -> impl IntoResponse {
    if state.questions.answer(&request.batch_id, request.answers) {
        (StatusCode::OK, Json(json!({"ok": true}))).into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "unknown or expired batch_id"})),
        )
            .into_response()
    }
}

#[derive(Debug, Deserialize)]
struct ProviderQuery {
    #[serde(default)]
    agent: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ProviderRequest {
    provider: String,
}

#[derive(Debug, Deserialize)]
struct AgentQuery {
    #[serde(default)]
    tier: Option<String>,
    /// Optional project workspace used to validate workspace-local skills.
    #[serde(default)]
    workspace_path: Option<String>,
}

async fn models_handler(State(state): State<ServerState>) -> Json<Value> {
    let active = state.config.active_provider();
    let summaries = state.config.provider_summaries();
    let models: Vec<Value> = summaries
        .iter()
        .find(|provider| provider.id == active)
        .map(|provider| {
            provider
                .models
                .iter()
                .map(|model| {
                    json!({
                        "id": model.id,
                        "name": model.label,
                        "key": model.key,
                        "provider": active,
                        "reasoning": model.reasoning,
                        "context": model.context,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Json(json!({ "models": models, "provider": active }))
}

async fn provider_handler(
    State(state): State<ServerState>,
    Query(query): Query<ProviderQuery>,
) -> Json<Value> {
    let active = state.config.active_provider();
    let summaries = state.config.provider_summaries();
    let active_provider = summaries.iter().find(|provider| provider.id == active);
    let effective = query
        .agent
        .as_deref()
        .map(|agent| effective_for(&state, agent, "workspace"));
    let legacy_env: Vec<&str> = legacy_env_names();
    Json(json!({
        "provider": active,
        "provider_label": active_provider.map(|provider| provider.label.clone()).unwrap_or_default(),
        "base_url": active_provider.map(|provider| provider.base_url.clone()).unwrap_or_default(),
        "model_flash": active_provider
            .and_then(|provider| provider.models.first())
            .map(|model| model.id.clone())
            .unwrap_or_default(),
        "model_pro": active_provider
            .and_then(|provider| provider.models.first())
            .map(|model| model.id.clone())
            .unwrap_or_default(),
        "has_key": active_provider.is_some_and(|provider| provider.has_key),
        "models": active_provider.map(|provider| provider.models.clone()).unwrap_or_default(),
        "providers": summaries,
        "issues": state.config.issues(),
        "config_file": state.config.has_file(),
        "legacy_env": legacy_env,
        "health": state.provider_health.lock().map(|health| health.clone()).unwrap_or_default(),
        "effective": effective,
    }))
}

async fn set_provider_handler(
    State(state): State<ServerState>,
    Json(request): Json<ProviderRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    state
        .config
        .set_active(request.provider.trim())
        .map_err(|error| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": error.to_string()})),
            )
        })?;
    Ok(Json(json!({
        "ok": true,
        "provider": state.config.active_provider(),
        "message": "Provider saved. The next run uses it; no restart needed.",
    })))
}

#[derive(Debug, Deserialize)]
struct ProviderSelector {
    #[serde(default)]
    provider: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ProviderKeyAddRequest {
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    label: String,
    secret: String,
}

#[derive(Debug, Deserialize)]
struct ProviderKeyActiveRequest {
    #[serde(default)]
    provider: Option<String>,
    id: String,
}

#[derive(Debug, Deserialize)]
struct ProviderUsageQuery {
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    key_id: Option<String>,
}

fn require_local(address: &SocketAddr) -> Result<(), (StatusCode, Json<Value>)> {
    if address.ip().is_loopback() {
        Ok(())
    } else {
        Err((StatusCode::FORBIDDEN, Json(json!({"error": "Local only"}))))
    }
}

fn canonical_provider(
    state: &ServerState,
    requested: Option<&str>,
) -> Result<String, (StatusCode, Json<Value>)> {
    let active = state.config.active_provider();
    let wanted = requested.map(str::trim).filter(|id| !id.is_empty());
    let target = wanted.unwrap_or(active.as_str());
    state
        .config
        .provider_summaries()
        .into_iter()
        .find(|provider| provider.id.eq_ignore_ascii_case(target))
        .map(|provider| provider.id)
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("unknown provider '{target}'")})),
            )
        })
}

fn provider_keys_payload(
    state: &ServerState,
    provider: &str,
) -> Result<Value, (StatusCode, Json<Value>)> {
    let report = state.config.provider_keys(provider).map_err(|error| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": error.to_string()})),
        )
    })?;
    let summaries = state.config.provider_summaries();
    let summary = summaries
        .iter()
        .find(|summary| summary.id == report.provider);
    let requested = summary
        .map(|summary| {
            if summary.default_model.trim().is_empty() {
                summary
                    .models
                    .first()
                    .map(|model| model.key.clone())
                    .unwrap_or_default()
            } else {
                summary.default_model.clone()
            }
        })
        .unwrap_or_default();
    let model = state
        .config
        .resolve_model(&report.provider, &requested)
        .map(|(_, model)| model)
        .unwrap_or(requested);
    Ok(json!({
        "provider": report.provider,
        "label": summary.map(|summary| summary.label.clone()).unwrap_or_default(),
        "base_url": summary.map(|summary| summary.base_url.clone()).unwrap_or_default(),
        "model": model,
        "has_key": !state.config.resolve_key(&report.provider).is_empty(),
        "active": report.active,
        "has_env": report.has_env,
        "keys": report.keys,
        "issues": state.config.issues(),
    }))
}

fn clear_provider_health(state: &ServerState, provider: &str) {
    if let Ok(mut health) = state.provider_health.lock() {
        health.remove(provider);
    }
}

async fn verify_provider_key(base_url: &str, api_key: &str) -> Result<(), (StatusCode, String)> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .user_agent("stark-rs/0.1")
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|error| {
            (
                StatusCode::BAD_GATEWAY,
                format!("Could not create the key check client: {error}"),
            )
        })?;
    let response = client
        .get(url)
        .bearer_auth(api_key)
        .send()
        .await
        .map_err(|error| {
            (
                StatusCode::BAD_GATEWAY,
                format!("Could not reach the provider to verify the key: {error}"),
            )
        })?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let code = status.as_u16();
    let message = match code {
        401 => "The provider rejected this key (401).".to_string(),
        403 => "This key is not authorized for the provider (403).".to_string(),
        429 => "The provider is rate-limiting key checks; try again shortly (429).".to_string(),
        _ => format!("The provider rejected the key check (HTTP {code})."),
    };
    let code = if code == 429 {
        StatusCode::TOO_MANY_REQUESTS
    } else {
        StatusCode::BAD_REQUEST
    };
    Err((code, message))
}

fn usage_window(value: Option<&Value>) -> Value {
    let Some(value) = value.filter(|value| value.is_object()) else {
        return Value::Null;
    };
    let Some(percent) = value.get("percent").and_then(Value::as_f64) else {
        return Value::Null;
    };
    json!({
        "status": value.get("status").and_then(Value::as_str).unwrap_or(""),
        "percent": percent.clamp(0.0, 100.0),
        "resets_at": value.get("resetsAt").and_then(Value::as_str).unwrap_or(""),
    })
}

fn parse_opencode_usage(value: &Value) -> Value {
    let Some(usage) = value.get("usage").filter(|usage| usage.is_object()) else {
        return Value::Null;
    };
    let rolling = usage_window(usage.get("rolling"));
    let weekly = usage_window(usage.get("weekly"));
    let monthly = usage_window(usage.get("monthly"));
    if rolling.is_null() && weekly.is_null() && monthly.is_null() {
        return Value::Null;
    }
    let mut out = json!({
        "rolling": rolling,
        "weekly": weekly,
        "monthly": monthly,
    });
    // The documented endpoint returns the three meters. Pass through any
    // dashboard-style fields if the gateway returns them so the desktop can
    // render totals without a backend change.
    if let Some(object) = out.as_object_mut() {
        for key in [
            "cost",
            "requests",
            "tokens",
            "total_cost",
            "total_requests",
            "total_tokens",
            "daily",
            "daily_cost",
            "by_model",
            "models",
            "breakdown",
            "details",
            "allowance",
        ] {
            if let Some(extra) = usage.get(key) {
                object.insert(key.to_string(), extra.clone());
            }
        }
    }
    out
}

async fn fetch_opencode_usage(base_url: &str, api_key: &str) -> Result<Value, String> {
    let url = format!("{}/usage", base_url.trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .user_agent("stark-rs/0.1")
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|error| format!("Could not create the usage client: {error}"))?;
    let response = client
        .get(url)
        .bearer_auth(api_key)
        .send()
        .await
        .map_err(|error| format!("Could not reach OpenCode usage: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(match status.as_u16() {
            401 => "OpenCode rejected this key (401).".to_string(),
            403 => "This key has no OpenCode Go subscription (403).".to_string(),
            429 => "OpenCode is rate-limiting usage requests; try again shortly (429).".to_string(),
            code => format!("OpenCode usage returned HTTP {code}."),
        });
    }
    let value: Value = response
        .json()
        .await
        .map_err(|error| format!("Could not parse OpenCode usage: {error}"))?;
    let usage = parse_opencode_usage(&value);
    if usage.is_null() {
        Err("OpenCode returned no usage meters for this key.".to_string())
    } else {
        Ok(usage)
    }
}

async fn provider_keys_handler(
    State(state): State<ServerState>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    Query(query): Query<ProviderSelector>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_local(&address)?;
    let provider = canonical_provider(&state, query.provider.as_deref())?;
    Ok(Json(provider_keys_payload(&state, &provider)?))
}

async fn add_provider_key_handler(
    State(state): State<ServerState>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    Json(request): Json<ProviderKeyAddRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_local(&address)?;
    let provider = canonical_provider(&state, request.provider.as_deref())?;
    let secret = request
        .secret
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim();
    if secret.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Enter an API key first."})),
        ));
    }
    if secret.len() > 4_096 || secret.chars().any(char::is_whitespace) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "That API key is not valid."})),
        ));
    }
    let summary = state
        .config
        .provider_summaries()
        .into_iter()
        .find(|summary| summary.id == provider)
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("unknown provider '{provider}'")})),
            )
        })?;
    verify_provider_key(&summary.base_url, secret)
        .await
        .map_err(|(status, error)| (status, Json(json!({"error": error}))))?;
    state
        .config
        .add_provider_key(&provider, &request.label, secret)
        .map_err(|error| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": error.to_string()})),
            )
        })?;
    clear_provider_health(&state, &provider);
    let mut payload = provider_keys_payload(&state, &provider)?;
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            "message".to_string(),
            json!("Key saved and active. The next run uses it."),
        );
    }
    Ok(Json(payload))
}

async fn activate_provider_key_handler(
    State(state): State<ServerState>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    Json(request): Json<ProviderKeyActiveRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_local(&address)?;
    let provider = canonical_provider(&state, request.provider.as_deref())?;
    state
        .config
        .activate_provider_key(&provider, &request.id)
        .map_err(|error| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": error.to_string()})),
            )
        })?;
    clear_provider_health(&state, &provider);
    let mut payload = provider_keys_payload(&state, &provider)?;
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            "message".to_string(),
            json!("Active key changed. The next run uses it."),
        );
    }
    Ok(Json(payload))
}

async fn remove_provider_key_handler(
    State(state): State<ServerState>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    axum::extract::Path(key_id): axum::extract::Path<String>,
    Query(query): Query<ProviderSelector>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_local(&address)?;
    let provider = canonical_provider(&state, query.provider.as_deref())?;
    state
        .config
        .remove_provider_key(&provider, &key_id)
        .map_err(|error| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": error.to_string()})),
            )
        })?;
    clear_provider_health(&state, &provider);
    let mut payload = provider_keys_payload(&state, &provider)?;
    if let Some(object) = payload.as_object_mut() {
        object.insert("message".to_string(), json!("API key removed."));
    }
    Ok(Json(payload))
}

#[derive(Debug, Deserialize)]
struct ContextUsageQuery {
    #[serde(rename = "topItems")]
    top_items: Option<String>,
    #[serde(rename = "includeText")]
    include_text: Option<String>,
    #[serde(rename = "includePrompt")]
    include_prompt: Option<String>,
}

fn truthy(value: &Option<String>) -> bool {
    value
        .as_deref()
        .is_some_and(|raw| raw == "true" || raw == "1")
}

async fn context_session_inputs(
    state: &ServerState,
    session_id: &str,
) -> Result<(std::path::PathBuf, String, String, Vec<Value>), (StatusCode, Json<Value>)> {
    let chat = state
        .store
        .get_chat(session_id)
        .await
        .ok()
        .flatten()
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(json!({"error": format!("Session not found: {session_id}")})),
            )
        })?;
    let workspace = chat
        .get("workspacePath")
        .and_then(Value::as_str)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| state.harness_root.clone());
    let model = chat
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let scope = chat
        .get("agentKey")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())
        .unwrap_or("agent")
        .to_string();
    let specs = stark_tools::tool_specs_for_scope("build", &scope);
    Ok((workspace, model, scope, specs))
}

async fn context_usage_handler(
    State(state): State<ServerState>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    Path(session_id): Path<String>,
    Query(query): Query<ContextUsageQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_local(&address)?;
    let (workspace, model, scope, specs) = context_session_inputs(&state, &session_id).await?;
    let top_items = query
        .top_items
        .as_deref()
        .and_then(|raw| raw.parse::<usize>().ok())
        .unwrap_or(12)
        .clamp(1, 50);
    let data = stark_core::context_usage::get(
        &state.store,
        &session_id,
        &workspace,
        &model,
        &scope,
        &specs,
        top_items,
        truthy(&query.include_text),
    )
    .await
    .map_err(|error| {
        if error.contains("Session not found") {
            (StatusCode::NOT_FOUND, Json(json!({"error": error})))
        } else {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error})),
            )
        }
    })?;
    Ok(Json(json!({ "data": data })))
}

async fn context_raw_handler(
    State(state): State<ServerState>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    Path(session_id): Path<String>,
    Query(query): Query<ContextUsageQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_local(&address)?;
    let (workspace, model, scope, specs) = context_session_inputs(&state, &session_id).await?;
    let data = stark_core::context_usage::raw(
        &state.store,
        &session_id,
        &workspace,
        &model,
        &scope,
        &specs,
        truthy(&query.include_prompt),
    )
    .await
    .map_err(|error| {
        if error.contains("Session not found") {
            (StatusCode::NOT_FOUND, Json(json!({"error": error})))
        } else {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error})),
            )
        }
    })?;
    Ok(Json(json!({ "data": data })))
}

async fn provider_usage_handler(
    State(state): State<ServerState>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    Query(query): Query<ProviderUsageQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_local(&address)?;
    let provider = canonical_provider(&state, query.provider.as_deref())?;
    let report = state.config.provider_keys(&provider).map_err(|error| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": error.to_string()})),
        )
    })?;
    let key_id = query
        .key_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .unwrap_or(report.active.as_str())
        .to_string();
    let base = json!({
        "provider": provider,
        "key_id": key_id,
        "checked_ms": now_millis(),
    });
    let respond = |usage: Value, error: Option<String>| {
        let mut value = base.clone();
        if let Some(object) = value.as_object_mut() {
            object.insert("usage".to_string(), usage);
            object.insert(
                "error".to_string(),
                error.map(Value::String).unwrap_or(Value::Null),
            );
        }
        Json(value)
    };
    if key_id.is_empty() {
        return Ok(respond(
            Value::Null,
            Some("No API key is configured.".to_string()),
        ));
    }
    let api_key = state.config.resolve_key_entry(&provider, &key_id);
    if api_key.is_empty() {
        return Ok(respond(
            Value::Null,
            Some("That API key is no longer saved.".to_string()),
        ));
    }
    if !provider.eq_ignore_ascii_case("opencode") {
        return Ok(respond(
            Value::Null,
            Some("Usage reporting is only available for OpenCode Go.".to_string()),
        ));
    }
    let base_url = state
        .config
        .provider_summaries()
        .into_iter()
        .find(|summary| summary.id == provider)
        .map(|summary| summary.base_url)
        .unwrap_or_default();
    match fetch_opencode_usage(&base_url, &api_key).await {
        Ok(usage) => Ok(respond(usage, None)),
        Err(error) => Ok(respond(Value::Null, Some(error))),
    }
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn agent_issues(registry: &AgentRegistry, key: &str) -> Vec<String> {
    let prefix = format!("{key}:");
    registry
        .issues()
        .iter()
        .filter(|issue| issue.starts_with(&prefix))
        .cloned()
        .collect()
}

fn agent_warnings(registry: &AgentRegistry, key: &str) -> Vec<String> {
    let prefix = format!("{key}:");
    registry
        .warnings()
        .iter()
        .filter(|warning| warning.starts_with(&prefix))
        .cloned()
        .collect()
}

fn builtin_spec(key: &str) -> Option<stark_core::AgentSpec> {
    stark_core::workspace_agents()
        .iter()
        .find(|spec| spec.key == key)
        .copied()
}

fn builtin_override(state: &ServerState, spec: stark_core::AgentSpec) -> Option<AgentFile> {
    state.config.agent(spec.key).or_else(|| {
        spec.aliases
            .iter()
            .find_map(|alias| state.config.agent(alias))
    })
}

async fn agents_config_handler(State(state): State<ServerState>) -> Json<Value> {
    let registry = agent_registry(&state);
    let mut agents: Vec<(i32, String, Value)> = Vec::new();
    for spec in stark_core::workspace_agents() {
        let effective = registry
            .get(spec.key)
            .cloned()
            .unwrap_or_else(|| (*effective_for(&state, spec.key, spec.tier)).clone());
        let issues = agent_issues(&registry, spec.key);
        let configured = builtin_override(&state, *spec);
        agents.push((
            effective.ui_order,
            spec.key.to_string(),
            json!({
                "key": spec.key,
                "display": effective.display,
                "description": effective.description,
                "tier": effective.tier,
                "builtin": true,
                "editable": true,
                "deletable": false,
                "resettable": configured.is_some(),
                "configured": configured.is_some(),
                "valid": issues.is_empty(),
                "errors": issues,
                "warnings": agent_warnings(&registry, spec.key),
                "override": configured,
                "effective": effective,
            }),
        ));
    }
    for (key, file) in state.config.agent_files() {
        // Built-in keys are listed above. Legacy alias files (coder.json) are
        // migrated into their canonical built-in, so they must not appear as
        // a second agent here.
        if stark_core::agent_for_scope(&key).is_some() {
            continue;
        }
        let effective = registry.get(&key).cloned();
        let issues = agent_issues(&registry, &key);
        let order = effective
            .as_ref()
            .map(|agent| agent.ui_order)
            .or(file.ui.as_ref().and_then(|ui| ui.order))
            .unwrap_or(1000);
        agents.push((
            order,
            key.clone(),
            json!({
                "key": key,
                "display": effective.as_ref().map(|agent| agent.display.clone()).unwrap_or_else(|| file.display.clone()),
                "description": effective.as_ref().map(|agent| agent.description.clone()).unwrap_or_else(|| file.description.clone()),
                "tier": effective.as_ref().map(|agent| agent.tier.clone()).unwrap_or_else(|| file.tier.clone()),
                "builtin": false,
                "editable": true,
                "deletable": true,
                "resettable": false,
                "configured": true,
                "valid": effective.is_some() && issues.is_empty(),
                "errors": issues,
                "warnings": agent_warnings(&registry, &key),
                "override": file,
                "effective": effective,
            }),
        ));
    }
    agents.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    Json(json!({
        "agents": agents.into_iter().map(|(_, _, value)| value).collect::<Vec<_>>(),
        "issues": registry.issues(),
        "warnings": registry.warnings(),
        "config_issues": state.config.issues(),
        "active_provider": state.config.active_provider(),
        "providers": state.config.provider_summaries(),
        "config_file": state.config.has_file(),
        "legacy_env": legacy_env_names(),
        "health": state.provider_health.lock().map(|health| health.clone()).unwrap_or_default(),
        "capabilities": {
            "agent_builder": true,
            "custom_agents": true,
            "custom_code_mode": true,
            "custom_routing": true,
            "routing_repos": true,
            "skill_pins": true,
            "agent_binding": true,
            "audit": true,
            "schema_version": 2,
        },
    }))
}

async fn agent_config_handler(
    State(state): State<ServerState>,
    Path(key): Path<String>,
    Query(query): Query<AgentQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let registry = agent_registry(&state);
    let requested = key.trim().to_ascii_lowercase();
    let canonical = registry
        .canonical_key(&requested)
        .unwrap_or_else(|| requested.clone());
    if registry.get(&canonical).is_none() && state.config.agent(&canonical).is_none() {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("unknown agent '{key}'")})),
        ));
    }
    let builtin = builtin_spec(&canonical);
    let effective = registry.get(&canonical).cloned().or_else(|| {
        builtin.map(|spec| {
            (*effective_for(&state, spec.key, query.tier.as_deref().unwrap_or(spec.tier))).clone()
        })
    });
    let issues = agent_issues(&registry, &canonical);
    let override_file = builtin
        .and_then(|spec| builtin_override(&state, spec))
        .or_else(|| state.config.agent(&canonical));
    Ok(Json(json!({
        "key": canonical,
        "display": effective.as_ref().map(|agent| agent.display.clone())
            .or_else(|| override_file.as_ref().map(|file| file.display.clone()))
            .unwrap_or_else(|| key.clone()),
        "tier": effective.as_ref().map(|agent| agent.tier.clone())
            .or_else(|| builtin.map(|spec| spec.tier.to_string()))
            .unwrap_or_else(|| "workspace".to_string()),
        "builtin": builtin.is_some(),
        "editable": true,
        "deletable": builtin.is_none(),
        "valid": effective.is_some() && issues.is_empty(),
        "errors": issues,
        "warnings": agent_warnings(&registry, &canonical),
        "override": override_file,
        "effective": effective,
    })))
}

async fn save_agent_handler(
    State(state): State<ServerState>,
    Path(key): Path<String>,
    Query(query): Query<AgentQuery>,
    Json(agent): Json<AgentFile>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let registry = agent_registry(&state);
    let requested = key.trim().to_ascii_lowercase();
    let canonical = registry
        .canonical_key(&requested)
        .unwrap_or_else(|| requested.clone());
    let workspace = query
        .workspace_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    let check = stark_core::validate_definition_in(
        &state.config,
        &state.harness_root,
        &canonical,
        &agent,
        &registry,
        workspace.as_deref(),
    );
    if !check.errors.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "invalid agent definition",
                "errors": check.errors,
                "warnings": check.warnings,
            })),
        ));
    }
    state
        .config
        .save_agent(&canonical, agent)
        .map_err(|error| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": error.to_string()})),
            )
        })?;
    let registry = agent_registry(&state);
    let effective = registry.get(&canonical).cloned();
    let mut warnings = check.warnings;
    warnings.extend(agent_warnings(&registry, &canonical));
    warnings.sort();
    warnings.dedup();
    let _ = state
        .store
        .record_audit(
            None,
            None,
            "agent_saved",
            Some(&canonical),
            None,
            &json!({
                "builtin": builtin_spec(&canonical).is_some(),
                "definition_hash": effective.as_ref().map(|agent| agent.definition_hash.as_str()),
            }),
        )
        .await;
    Ok(Json(json!({
        "ok": true,
        "key": canonical,
        "builtin": builtin_spec(&canonical).is_some(),
        "warnings": warnings,
        "override": state.config.agent(&canonical),
        "effective": effective,
        "errors": effective.is_none().then(|| agent_issues(&registry, &canonical)),
    })))
}

async fn delete_agent_handler(
    State(state): State<ServerState>,
    Path(key): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let registry = agent_registry(&state);
    let requested = key.trim().to_ascii_lowercase();
    let canonical = registry
        .canonical_key(&requested)
        .unwrap_or_else(|| requested.clone());
    let builtin = builtin_spec(&canonical).is_some();
    if !builtin && state.config.agent(&canonical).is_none() {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("unknown agent '{key}'")})),
        ));
    }
    state.config.delete_agent(&canonical).map_err(|error| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": error.to_string()})),
        )
    })?;
    // A reset must also remove legacy alias files; otherwise coder.json would
    // immediately re-apply as a developer override.
    if let Some(spec) = builtin_spec(&canonical) {
        for alias in spec.aliases {
            let _ = state.config.delete_agent(alias);
        }
    }
    let registry = agent_registry(&state);
    let effective = registry.get(&canonical).cloned();
    let _ = state
        .store
        .record_audit(
            None,
            None,
            if builtin {
                "agent_reset"
            } else {
                "agent_deleted"
            },
            Some(&canonical),
            None,
            &json!({
                "builtin": builtin,
                "definition_hash": effective.as_ref().map(|agent| agent.definition_hash.as_str()),
            }),
        )
        .await;
    Ok(Json(json!({
        "ok": true,
        "key": canonical,
        "builtin": builtin,
        "reset": builtin,
        "deleted": !builtin,
        "effective": effective,
    })))
}

#[derive(Debug, Default, Deserialize)]
struct PreviewRequest {
    #[serde(default)]
    draft: Option<AgentFile>,
    #[serde(default)]
    workspace_path: String,
    #[serde(default)]
    mode: String,
}

fn tool_names(specs: &[Value]) -> Vec<String> {
    specs
        .iter()
        .filter_map(|spec| {
            spec.get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect()
}

async fn preview_agent_handler(
    State(state): State<ServerState>,
    Path(key): Path<String>,
    Json(request): Json<PreviewRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let registry = agent_registry(&state);
    let requested = key.trim().to_ascii_lowercase();
    let canonical = registry
        .canonical_key(&requested)
        .unwrap_or_else(|| requested.clone());
    let builtin = builtin_spec(&canonical);
    let file = request
        .draft
        .or_else(|| state.config.agent(&canonical))
        .or_else(|| builtin.map(|_| AgentFile::default()));
    let Some(file) = file else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("unknown agent '{key}'")})),
        ));
    };
    let workspace = if request.workspace_path.trim().is_empty() {
        state.harness_root.clone()
    } else {
        PathBuf::from(request.workspace_path.trim())
    };
    let workspace_hint = (!request.workspace_path.trim().is_empty()).then_some(workspace.as_path());
    let check = stark_core::validate_definition_in(
        &state.config,
        &state.harness_root,
        &canonical,
        &file,
        &registry,
        workspace_hint,
    );
    if !check.errors.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "invalid agent definition",
                "errors": check.errors,
                "warnings": check.warnings,
            })),
        ));
    }
    let effective = resolve_definition(&state.config, &state.harness_root, &canonical, &file)
        .map_err(|error| (StatusCode::BAD_REQUEST, Json(json!({"error": error}))))?;
    let workspace_id = state
        .store
        .workspace_id_for_path(workspace.to_string_lossy().as_ref());
    let mode = if request.mode.trim().is_empty() {
        "build"
    } else {
        request.mode.trim()
    };
    let system_prompt = preview_system_prompt(
        &effective,
        &workspace,
        &workspace_id,
        &state.harness_root,
        mode,
    )
    .await;
    let skills =
        stark_tools::catalog_entries(&workspace, &state.harness_root, effective.skills.as_deref())
            .await;
    let (codemode_mode, codemode_available) =
        stark_core::codemode_mode(&canonical, effective.tools.as_deref(), 0);
    let full = codemode_mode.full;
    let direct = stark_tools::tool_specs_for_run_with_code_mode_full(
        mode,
        &canonical,
        &effective.access,
        &HashSet::new(),
        effective.tools.as_deref(),
        effective.mcp.as_deref(),
        codemode_mode,
    );
    let program = if codemode_available {
        stark_tools::program_specs_for_run_full(
            mode,
            &canonical,
            &effective.access,
            effective.tools.as_deref(),
            effective.mcp.as_deref(),
            full,
        )
    } else {
        Vec::new()
    };
    let mut warnings = check.warnings;
    warnings.extend(agent_warnings(&registry, &canonical));
    Ok(Json(json!({
        "ok": true,
        "key": canonical,
        "builtin": builtin.is_some(),
        "effective": effective,
        "system_prompt": system_prompt,
        "prompt_tokens": stark_core::estimate_prompt_tokens(&system_prompt),
        "skills": skills,
        "tools": {
            "direct": tool_names(&direct),
            "program": tool_names(&program),
            "direct_specs": direct,
            "program_specs": program,
        },
        "warnings": warnings,
    })))
}

#[derive(Debug, Default, Deserialize)]
struct DuplicateRequest {
    #[serde(default)]
    key: String,
    #[serde(default)]
    display: Option<String>,
}

async fn duplicate_agent_handler(
    State(state): State<ServerState>,
    Path(key): Path<String>,
    Json(request): Json<DuplicateRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let registry = agent_registry(&state);
    let requested = key.trim().to_ascii_lowercase();
    let canonical = registry
        .canonical_key(&requested)
        .unwrap_or_else(|| requested.clone());
    let Some(source) = registry.get(&canonical).cloned() else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("unknown agent '{key}'")})),
        ));
    };
    let new_key = request.key.trim().to_ascii_lowercase();
    if new_key.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "duplicate requires a new key"})),
        ));
    }
    let display = request
        .display
        .filter(|display| !display.trim().is_empty())
        .unwrap_or_else(|| format!("{} Copy", source.display));
    let mut file = state.config.agent(&canonical).unwrap_or_default();
    file.key = new_key.clone();
    file.display = display;
    file.description = source.description.clone();
    file.tier = source.tier.clone();
    file.access = Some(source.access.clone());
    // A custom agent has no compiled base instructions, so a duplicate of a
    // general-profile built-in must carry those instructions in its persona.
    let base_instructions = if source.prompt_profile == "general" {
        stark_core::agent_for_scope(&canonical).map(|spec| spec.instructions)
    } else {
        None
    };
    let persona = [
        source.persona.clone(),
        base_instructions.map(str::to_string),
    ]
    .into_iter()
    .flatten()
    .filter(|value| !value.trim().is_empty())
    .collect::<Vec<_>>()
    .join("\n\n");
    file.prompt = Some(stark_config::AgentPromptFile {
        profile: Some(source.prompt_profile.clone()),
        persona: (!persona.is_empty()).then_some(persona),
    });
    file.system_prompt = None;
    let read_only = source.access == "read";
    // The tool list copies verbatim (minus read-blocked tools for read-only
    // customs): `execute` in the list is the Code Mode capability.
    file.tools = source.tools.as_ref().map(|tools| {
        tools
            .iter()
            // A read-only custom agent cannot carry mutating tools. Built-in
            // read-only agents enforce the same rule at the surface layer.
            .filter(|tool| !read_only || !stark_tools::is_read_blocked(tool))
            .cloned()
            .collect()
    });
    file.skills = Some(source.skills.clone().unwrap_or_else(|| {
        // Built-in skills are always available when the skill tool
        // is present; baking them into a duplicate's configured
        // list would hard-fail validation for agents without it.
        stark_tools::skill_names(&state.harness_root, &state.harness_root)
            .into_iter()
            .filter(|name| name != "opencode" && name != "report")
            .collect()
    }));
    file.mcp = Some(
        source
            .mcp
            .clone()
            .unwrap_or_else(|| stark_tools::configured_servers(&state.harness_root)),
    );
    file.aliases = None;
    file.delegation = Some(stark_config::AgentDelegationFile {
        delegatable: Some(source.delegatable),
        can_delegate: Some(source.can_delegate),
        can_spawn: Some(source.can_spawn),
    });
    file.ui = Some(stark_config::AgentUiFile {
        visible: Some(source.ui_visible),
        order: Some(source.ui_order),
    });
    file.routing = (!source.routing_workspace_kinds.is_empty()
        || !source.routing_paths.is_empty()
        || !source.routing_repos.is_empty())
    .then(|| stark_config::AgentRoutingFile {
        workspace_kinds: source.routing_workspace_kinds.clone(),
        paths: source.routing_paths.clone(),
        repos: source.routing_repos.clone(),
    });
    let check = validate_definition(
        &state.config,
        &state.harness_root,
        &new_key,
        &file,
        &registry,
    );
    if !check.errors.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "invalid duplicate",
                "errors": check.errors,
                "warnings": check.warnings,
            })),
        ));
    }
    state.config.save_agent(&new_key, file).map_err(|error| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": error.to_string()})),
        )
    })?;
    let registry = agent_registry(&state);
    Ok(Json(json!({
        "ok": true,
        "key": new_key,
        "source": canonical,
        "effective": registry.get(&new_key),
    })))
}

async fn agent_catalog_handler(State(state): State<ServerState>) -> Json<Value> {
    let registry = agent_registry(&state);
    let tools: Vec<Value> = stark_tools::contract()
        .exposed_tools()
        .filter(|tool| stark_tools::is_implemented(&tool.name))
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters,
                "program": stark_tools::is_program(&tool.name),
                "codemode": stark_tools::is_codemode(&tool.name),
                "read_blocked": stark_tools::is_read_blocked(&tool.name),
                "plan_write": stark_tools::is_plan_write(&tool.name),
            })
        })
        .collect();
    let agents: Vec<Value> = registry
        .visible()
        .into_iter()
        .map(|agent| {
            json!({
                "key": agent.key,
                "display": agent.display,
                "description": agent.description,
                "tier": agent.tier,
                "builtin": agent.builtin,
                "access": agent.access,
                "prompt_profile": agent.prompt_profile,
                "tools": agent.tools,
                "ui_order": agent.ui_order,
                "routing": {
                    "workspace_kinds": agent.routing_workspace_kinds,
                    "paths": agent.routing_paths,
                },
            })
        })
        .collect();
    let mcp = stark_tools::McpManager::global()
        .map(|manager| manager.status_snapshot())
        .unwrap_or_default();
    Json(json!({
        "schema_version": 2,
        "capabilities": {
            "agent_builder": true,
            "custom_agents": true,
            "custom_code_mode": true,
            "custom_routing": true,
            "routing_repos": true,
            "skill_pins": true,
            "agent_binding": true,
            "audit": true,
            "duplicate": true,
            "preview": true,
        },
        "agents": agents,
        "tools": tools,
        "skills": stark_tools::skill_names(&state.harness_root, &state.harness_root),
        "mcp": mcp,
        "mcp_configured": stark_tools::configured_servers(&state.harness_root),
        "providers": state.config.provider_summaries(),
        "active_provider": state.config.active_provider(),
        "issues": registry.issues(),
        "warnings": registry.warnings(),
    }))
}

/// Build one portable backup zip. Excludes `.env`, models, logs and WAL.
async fn export_data_handler(
    State(state): State<ServerState>,
) -> Result<Response, (StatusCode, Json<Value>)> {
    let path = data_transfer::export(&state.harness_root, &state.store)
        .await
        .map_err(server_error)?;
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|error| server_error(format!("cannot read export {}: {error}", path.display())))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("stark-backup.zip")
        .to_string();
    let mut response = Response::new(axum::body::Body::from(bytes));
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/zip"),
    );
    if let Ok(value) =
        axum::http::HeaderValue::from_str(&format!("attachment; filename=\"{name}\""))
    {
        response
            .headers_mut()
            .insert(axum::http::header::CONTENT_DISPOSITION, value);
    }
    Ok(response)
}

/// Stage an uploaded backup. Applied on the next start (the DB is live here).
async fn import_data_handler(
    State(state): State<ServerState>,
    mut multipart: Multipart,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let mut bytes: Option<Vec<u8>> = None;
    let mut projects_root: Option<String> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|error| bad_request(format!("invalid upload: {error}")))?
    {
        let name = field.name().unwrap_or("").to_string();
        if name == "projects_root" {
            projects_root = Some(
                field
                    .text()
                    .await
                    .map_err(|error| bad_request(format!("invalid projects_root: {error}")))?,
            );
        } else if name == "file" {
            bytes = Some(
                field
                    .bytes()
                    .await
                    .map_err(|error| bad_request(format!("cannot read upload: {error}")))?
                    .to_vec(),
            );
        }
    }
    let bytes = bytes.ok_or_else(|| bad_request("upload a Stark backup zip as 'file'"))?;
    let staged = data_transfer::stage_import(&state.harness_root, &bytes, projects_root.as_deref())
        .map_err(bad_request)?;
    Ok(Json(staged))
}

fn server_error(message: impl Into<String>) -> (StatusCode, Json<Value>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": message.into() })),
    )
}

/// Harness locations for Settings. Never includes secrets.
async fn harness_handler(State(state): State<ServerState>) -> Json<Value> {
    let exe = std::env::current_exe()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    Json(json!({
        "harness_root": state.harness_root.to_string_lossy(),
        "install_path": exe,
        "workspaces": state
            .registry
            .list()
            .into_iter()
            .map(|record| {
                let exists = std::path::Path::new(&record.path).is_dir();
                json!({
                    "id": record.id,
                    "name": record.name,
                    "path": record.path,
                    "repo": record.repo,
                    "branch": record.branch,
                    "exists": exists,
                })
            })
            .collect::<Vec<_>>(),
    }))
}

#[derive(Debug, Deserialize)]
struct MigrationImportRequest {
    source: String,
}

fn migration_candidate(label: &str, root: PathBuf, active: &std::path::Path) -> Value {
    let chats = root.join(".deep_agents").join("chats.db");
    let sessions = root.join(".deep_agents").join("sessions");
    let config_dir = root.join(".deep_agents").join("config");
    let is_active = same_path(&root, active);
    json!({
        "id": label,
        "path": root.to_string_lossy(),
        "active": is_active,
        "has_chats_db": chats.is_file(),
        "has_sessions": sessions.is_dir(),
        "has_config": config_dir.is_dir(),
    })
}

fn same_path(left: &std::path::Path, right: &std::path::Path) -> bool {
    let normalize = |p: &std::path::Path| {
        std::fs::canonicalize(p)
            .map(|path| path.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_else(|_| p.to_string_lossy().to_ascii_lowercase())
    };
    normalize(left) == normalize(right)
}

/// One-time import sources. Never merged automatically; the user picks a
/// source in Settings and this copies it over the active harness root after
/// backing the active files up to `.bak`.
async fn migration_status_handler(State(state): State<ServerState>) -> Json<Value> {
    let active = state.harness_root.clone();
    let mut candidates = Vec::new();
    #[cfg(windows)]
    {
        let appdata = std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(r"C:\Users\Public"));
        candidates.push(migration_candidate(
            "appdata",
            appdata.join("com.stark.workspace"),
            &active,
        ));
    }
    // Repo root heuristic: only listed when it actually holds harness data.
    if let Ok(cwd) = std::env::current_dir() {
        for ancestor in [cwd.clone()]
            .into_iter()
            .chain(cwd.ancestors().map(PathBuf::from))
            .take(4)
        {
            if ancestor.join("backend-rs").join("Cargo.toml").exists()
                && !same_path(&ancestor, &active)
            {
                candidates.push(migration_candidate("repo", ancestor, &active));
                break;
            }
        }
    }
    Json(json!({ "active": active.to_string_lossy(), "candidates": candidates }))
}

async fn migration_import_handler(
    State(state): State<ServerState>,
    Json(request): Json<MigrationImportRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let source_raw = request.source.trim();
    if source_raw.is_empty() {
        return Err(bad_request("pick a migration source"));
    }
    // Either a known candidate id or an explicit folder path (e.g. a repo
    // root that currently holds the harness data). Paths are validated: they
    // must exist, contain `.deep_agents`, and differ from the active root.
    let status = migration_status_handler(State(state.clone())).await;
    let mut source = status
        .get("candidates")
        .and_then(serde_json::Value::as_array)
        .and_then(|candidates| {
            candidates.iter().find(|candidate| {
                candidate
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|id| id.eq_ignore_ascii_case(source_raw))
            })
        })
        .and_then(|candidate| {
            candidate
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from)
        });
    if source.is_none() {
        let candidate = PathBuf::from(source_raw);
        if candidate.is_absolute() && candidate.join(".deep_agents").is_dir() {
            source = Some(candidate);
        }
    }
    let Some(source) = source else {
        return Err(bad_request(format!(
            "unknown migration source '{source_raw}' (use a listed id or a folder containing .deep_agents)"
        )));
    };
    if same_path(&source, &state.harness_root) {
        return Err(bad_request(
            "that source is already the active harness root",
        ));
    }
    let deep = |name: &str| {
        (
            source.join(".deep_agents").join(name),
            state.harness_root.join(".deep_agents").join(name),
        )
    };
    let mut copied: Vec<String> = Vec::new();
    for name in ["chats.db", "sessions", "config", "workspaces.json"] {
        let (from, to) = deep(name);
        if !from.exists() {
            continue;
        }
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| bad_request(format!("cannot create harness dir: {error}")))?;
        }
        if to.exists() {
            let backup = to.with_extension(format!(
                "{}.bak",
                to.extension().and_then(|ext| ext.to_str()).unwrap_or("db")
            ));
            let _ = std::fs::remove_file(&backup);
            let _ = std::fs::remove_dir_all(&backup);
            if std::fs::rename(&to, &backup).is_err() {
                let _ = std::fs::copy(&to, &backup);
            }
        }
        let outcome = if from.is_dir() {
            copy_dir_all(&from, &to).map_err(bad_request)
        } else {
            std::fs::copy(&from, &to)
                .map(|_| ())
                .map_err(|error| bad_request(format!("cannot copy {name}: {error}")))
        };
        outcome?;
        copied.push(name.to_string());
    }
    if copied.is_empty() {
        return Err(bad_request(
            "nothing to import: source has no chats, sessions, or config",
        ));
    }
    Ok(Json(json!({
        "ok": true,
        "source": source.to_string_lossy(),
        "copied": copied,
        "message": "Imported. Restart the app to use the migrated data.",
    })))
}

fn copy_dir_all(from: &std::path::Path, to: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|error| format!("cannot create dir: {error}"))?;
    for entry in std::fs::read_dir(from).map_err(|error| format!("cannot list dir: {error}"))? {
        let entry = entry.map_err(|error| format!("cannot read entry: {error}"))?;
        let dest = to.join(entry.file_name());
        let kind = entry
            .file_type()
            .map_err(|error| format!("cannot stat: {error}"))?;
        if kind.is_dir() {
            copy_dir_all(&entry.path(), &dest)?;
        } else {
            std::fs::copy(entry.path(), &dest).map_err(|error| format!("cannot copy: {error}"))?;
        }
    }
    Ok(())
}

fn workspace_path(state: &ServerState, id: &str) -> Option<String> {
    let canonical = stark_store::canonical_workspace_id(id);
    state
        .registry
        .get(&canonical)
        .map(|workspace| workspace.path)
}

fn bad_request(message: impl Into<String>) -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": message.into()})),
    )
}

fn not_found(message: impl Into<String>) -> (StatusCode, Json<Value>) {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"error": message.into()})),
    )
}

async fn workspaces_handler(State(state): State<ServerState>) -> Json<Value> {
    let mut harness: Vec<Value> = Vec::new();
    let mut projects = Vec::new();
    for record in state.registry.list() {
        let (chat_count, updated_at) = state.store.chat_stats(&record.id).await;
        let exists = std::path::Path::new(&record.path).is_dir();
        let updated_at = if updated_at.is_empty() {
            record.added_at.clone()
        } else {
            updated_at
        };
        let item = json!({
            "id": record.id,
            "name": record.name,
            "path": record.path,
            "exists": exists,
            "chatCount": chat_count,
            "addedAt": record.added_at,
            "updatedAt": updated_at,
            "isHarness": record.id == stark_store::HARNESS_WORKSPACE_ID,
            "agentKey": record.agent_key,
        });
        if record.id == stark_store::HARNESS_WORKSPACE_ID {
            harness.push(item);
        } else {
            projects.push(item);
        }
    }
    projects.sort_by(|left, right| {
        right["updatedAt"]
            .as_str()
            .unwrap_or("")
            .cmp(left["updatedAt"].as_str().unwrap_or(""))
    });
    harness.extend(projects);
    Json(json!({"workspaces": harness}))
}

#[derive(Debug, Deserialize)]
struct AddWorkspaceRequest {
    #[serde(default)]
    path: String,
    #[serde(default)]
    name: String,
}

async fn add_workspace_handler(
    State(state): State<ServerState>,
    Json(request): Json<AddWorkspaceRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let record = state
        .registry
        .add(&request.path, &request.name)
        .map_err(bad_request)?;
    Ok(Json(json!({
        "id": record.id,
        "name": record.name,
        "path": record.path,
        "exists": true,
        "chatCount": 0,
        "addedAt": record.added_at,
        "updatedAt": record.added_at,
        "isHarness": record.id == stark_store::HARNESS_WORKSPACE_ID,
        "agentKey": record.agent_key,
    })))
}

/// Re-clone a registered workspace whose folder is missing on this machine.
async fn clone_workspace_handler(
    State(state): State<ServerState>,
    Path(workspace_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let registry = stark_store::WorkspaceRegistry::new(&state.harness_root);
    let record = registry
        .list()
        .into_iter()
        .find(|workspace| workspace.id == workspace_id)
        .ok_or_else(|| not_found(format!("unknown workspace '{workspace_id}'")))?;
    let Some(repo) = record.repo.as_deref().filter(|repo| !repo.is_empty()) else {
        return Err(bad_request(format!(
            "workspace '{}' has no stored repo URL",
            record.name
        )));
    };
    stark_store::validate_repo_url(repo)
        .map_err(|error| bad_request(format!("invalid repository URL: {error}")))?;
    let path = PathBuf::from(&record.path);
    if path.is_dir() {
        return Ok(Json(
            json!({ "ok": true, "already": true, "path": record.path }),
        ));
    }
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| bad_request(format!("cannot create {}: {error}", parent.display())))?;
    }
    let mut command = tokio::process::Command::new("git");
    command.arg("clone").arg("--depth").arg("1");
    if let Some(branch) = record.branch.as_deref().filter(|branch| !branch.is_empty()) {
        stark_store::validate_branch_name(branch)
            .map_err(|error| bad_request(format!("invalid branch: {error}")))?;
        command.arg("--branch").arg(branch);
    }
    stark_sandbox::secrets::scrub_tokio_command(&mut command);
    command.env("GIT_TERMINAL_PROMPT", "0");
    let output = command
        .arg("--")
        .arg(repo)
        .arg(&path)
        .output()
        .await
        .map_err(|error| server_error(format!("cannot run git: {error}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: String = stderr
            .chars()
            .rev()
            .take(800)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        let _ = tokio::fs::remove_dir_all(&path).await;
        return Err(server_error(format!("git clone failed: {}", tail.trim())));
    }
    Ok(Json(json!({
        "ok": true,
        "already": false,
        "path": record.path,
        "repo": repo,
    })))
}

async fn remove_workspace_handler(
    State(state): State<ServerState>,
    Path(workspace_id): Path<String>,
) -> Json<Value> {
    let status = if state.registry.remove(&workspace_id) {
        "ok"
    } else {
        "not found"
    };
    Json(json!({"status": status}))
}

fn chat_run_status(chat: &Value, running: bool) -> &'static str {
    if running {
        return "running";
    }
    if chat["lastKind"].as_str() == Some("aborted") {
        return "aborted";
    }
    match chat["lastRole"].as_str().unwrap_or("") {
        "error" => "failed",
        "agent" | "assistant" => "done",
        _ => "idle",
    }
}

async fn chats_handler(
    State(state): State<ServerState>,
    Path(workspace_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if workspace_path(&state, &workspace_id).is_none() {
        return Err(not_found("workspace not found"));
    }
    let mut chats = state.store.list_chats(&workspace_id).await;
    for chat in &mut chats {
        let chat_id = chat["id"].as_str().unwrap_or_default();
        let status = chat_run_status(
            chat,
            state.runs.is_running(chat_id) || stark_core::child_run_active(chat_id),
        );
        chat["status"] = Value::String(status.to_string());
    }
    Ok(Json(json!({"chats": chats})))
}

#[derive(Debug, Deserialize)]
struct CreateChatRequest {
    #[serde(default)]
    title: String,
    #[serde(default = "default_model")]
    model: String,
}

fn default_model() -> String {
    "Automatic Fallback".to_string()
}

async fn create_chat_handler(
    State(state): State<ServerState>,
    Path(workspace_id): Path<String>,
    Json(request): Json<CreateChatRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let Some(path) = workspace_path(&state, &workspace_id) else {
        return Err(not_found("workspace not found"));
    };
    let chat = state
        .store
        .create_chat(&workspace_id, &path, &request.title, &request.model)
        .await
        .map_err(|error| bad_request(error.to_string()))?;
    Ok(Json(chat))
}

async fn chat_handler(
    State(state): State<ServerState>,
    Path((_workspace_id, chat_id)): Path<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    match state.store.get_chat(&chat_id).await {
        Ok(Some(mut chat)) => {
            // Interruption is derived, never written: an unfinished TurnStarted
            // without a matching TurnComplete/TurnAborted means the turn did
            // not settle. New chats have no turns, running chats are skipped
            // by checking the live run registry first.
            if state.runs.subscribe(&chat_id).is_none()
                && !stark_core::child_run_active(&chat_id)
                && let Some(path) =
                    stark_store::rollout::find_rollout(&state.harness_root, &chat_id)
            {
                let lines = stark_store::rollout::read_rollout(&path);
                if let Some(turn_id) = stark_store::rollout::unfinished_turn(&lines) {
                    chat["interrupted_turn_id"] = Value::String(turn_id);
                }
            }
            Ok(Json(chat))
        }
        Ok(None) => Err(not_found("chat not found")),
        Err(error) => Err(bad_request(error.to_string())),
    }
}

async fn delete_chat_handler(
    State(state): State<ServerState>,
    Path((_workspace_id, chat_id)): Path<(String, String)>,
) -> Json<Value> {
    state.permissions.reject_session(&chat_id).await;
    state.forms.cancel_session(&chat_id).await;
    let ok = state.store.delete_chat(&chat_id).await.unwrap_or(false);
    if ok {
        let _ = state.store.remove_session_search(&chat_id).await;
        // Upstream session.deleted: forget watches for the session.
        watches::forget_session(&state, &chat_id).await;
    }
    state.runs.forget(&chat_id);
    Json(json!({"status": if ok { "ok" } else { "not found" }}))
}

#[derive(Debug, Deserialize)]
struct RenameChatRequest {
    #[serde(default)]
    title: String,
}

async fn rename_chat_handler(
    State(state): State<ServerState>,
    Path((_workspace_id, chat_id)): Path<(String, String)>,
    Json(request): Json<RenameChatRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let ok = state
        .store
        .update_chat_title(&chat_id, &request.title)
        .await
        .map_err(|error| bad_request(error.to_string()))?;
    if ok {
        let _ = state
            .store
            .rename_session_search(&chat_id, &request.title)
            .await;
        Ok(Json(json!({"status": "ok"})))
    } else {
        Err(not_found("chat not found"))
    }
}

#[derive(Debug, Deserialize)]
struct AddMessageRequest {
    #[serde(default = "default_role")]
    role: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    metadata: Option<Value>,
}

fn default_role() -> String {
    "user".to_string()
}

async fn add_message_handler(
    State(state): State<ServerState>,
    Path((_workspace_id, chat_id)): Path<(String, String)>,
    Json(request): Json<AddMessageRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if state
        .store
        .get_chat(&chat_id)
        .await
        .ok()
        .flatten()
        .is_none()
    {
        return Err(not_found("chat not found"));
    }
    let message = state
        .store
        .add_message(
            &chat_id,
            &request.role,
            &request.content,
            request.metadata.as_ref(),
        )
        .await
        .map_err(|error| bad_request(error.to_string()))?;
    Ok(Json(message))
}

async fn ui_state_handler(State(state): State<ServerState>) -> Json<Value> {
    let value = tokio::fs::read_to_string(&state.ui_state_path)
        .await
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({}));
    Json(value)
}

async fn save_ui_state_handler(
    State(state): State<ServerState>,
    Json(value): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if let Some(parent) = state.ui_state_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| bad_request(error.to_string()))?;
    }
    let text =
        serde_json::to_string_pretty(&value).map_err(|error| bad_request(error.to_string()))?;
    tokio::fs::write(&state.ui_state_path, text)
        .await
        .map_err(|error| bad_request(error.to_string()))?;
    Ok(Json(json!({"ok": true})))
}

async fn undo_run_handler(
    State(state): State<ServerState>,
    Path(run_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let mut roots = vec![state.harness_root.clone()];
    roots.extend(
        state
            .registry
            .list()
            .into_iter()
            .map(|workspace| std::path::PathBuf::from(workspace.path)),
    );
    for root in roots {
        if let Some((ok, messages)) = Checkpoint::restore_run_any(&root, &run_id) {
            return Ok(Json(json!({
                "status": "undone",
                "ok": ok,
                "results": messages,
            })));
        }
    }
    Err(not_found("This run is no longer available for undo."))
}

async fn session_reset_handler() -> Json<Value> {
    Json(json!({"ok": true}))
}

#[derive(Debug, Deserialize)]
struct CreateGroupRequest {
    #[serde(default)]
    title: String,
    #[serde(default)]
    goal: String,
    #[serde(default)]
    workspace_id: String,
    #[serde(default)]
    workspace_path: String,
    #[serde(default)]
    members: Value,
    #[serde(default)]
    milestones: Value,
    #[serde(default)]
    schedule: Value,
    #[serde(default)]
    start_mode: String,
    #[serde(default)]
    start_at: Value,
    #[serde(default)]
    recurrence: String,
    #[serde(default)]
    repeat_active: Option<bool>,
    #[serde(default)]
    plan_review: Option<bool>,
    #[serde(default)]
    auto_plan: Option<bool>,
    #[serde(default)]
    planner_agent: String,
    #[serde(default)]
    max_parallel: Option<i64>,
    #[serde(default)]
    standup_minutes: Option<i64>,
}

async fn create_group_handler(
    State(state): State<ServerState>,
    Json(request): Json<CreateGroupRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let goal = request.goal.trim();
    let title = if request.title.trim().is_empty() {
        goal
    } else {
        request.title.trim()
    };
    if goal.is_empty() && title.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "goal is required"})),
        ));
    }
    let goal = if goal.is_empty() { title } else { goal };
    let requested_path = request.workspace_path.trim();
    let workspace = if !requested_path.is_empty() {
        let path = FsPath::new(requested_path);
        if !path.is_dir() {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("workspace folder not found: {requested_path}")})),
            ));
        }
        let found = state.registry.find_by_path(requested_path);
        match found {
            Some(record) => record,
            None => state
                .registry
                .add(
                    requested_path,
                    if title.is_empty() { "Project" } else { title },
                )
                .map_err(|error| (StatusCode::BAD_REQUEST, Json(json!({"error": error}))))?,
        }
    } else if !request.workspace_id.trim().is_empty() {
        state
            .registry
            .get(request.workspace_id.trim())
            .ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "workspace not found"})),
                )
            })?
    } else {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "workspace_id or workspace_path is required"})),
        ));
    };
    let schedule = request.schedule;
    let milestones = if request.milestones.is_null() {
        json!([])
    } else {
        request.milestones
    };
    let members = if request.members.is_null() {
        json!([])
    } else {
        request.members
    };
    let start_mode = if request.start_mode.trim().is_empty() {
        schedule
            .get("start_mode")
            .and_then(Value::as_str)
            .unwrap_or("now")
            .to_string()
    } else {
        request.start_mode.trim().to_string()
    };
    let start_at = if request.start_at.is_null() {
        schedule.get("start_at").cloned().unwrap_or(Value::Null)
    } else {
        request.start_at
    };
    let recurrence = if request.recurrence.trim().is_empty() {
        schedule
            .get("recurrence")
            .and_then(Value::as_str)
            .unwrap_or("none")
            .to_string()
    } else {
        request.recurrence.trim().to_string()
    };
    let manifest = json!({
        "id": format!("{}-{}", slug_for_group(title), &Uuid::new_v4().simple().to_string()[..6]),
        "title": title,
        "goal": goal,
        "workspace_path": workspace.path,
        "owner": "localhost",
        "members": members,
        "milestones": milestones,
        "schedule": {
            "start_mode": start_mode,
            "start_at": start_at,
            "recurrence": recurrence,
        },
        "start_mode": start_mode,
        "start_at": start_at,
        "recurrence": recurrence,
        "repeat_active": request.repeat_active.unwrap_or(recurrence != "none"),
        "plan_review": request.plan_review.unwrap_or(true),
        "auto_plan": request.auto_plan.unwrap_or(true),
        "planner_agent": if request.planner_agent.trim().is_empty() { "orchestrator" } else { request.planner_agent.trim() },
        "max_parallel": request.max_parallel.unwrap_or(1).clamp(1, 8),
        "standup_minutes": request.standup_minutes.unwrap_or(30).clamp(0, 24 * 60),
    });
    let detail = state
        .groups
        .create(&manifest, &workspace.id)
        .await
        .map_err(group_error)?;
    let id = detail["id"].as_str().unwrap_or_default();
    Ok(Json(json!({
        "id": id,
        "path": detail["path"],
        "workspace_path": detail["workspace_path"],
        "title": title,
        "project": detail["project"],
        "members": detail["members"],
        "milestones": detail["milestones"],
        "items": detail["items"],
    })))
}

fn slug_for_group(value: &str) -> String {
    let mut slug = String::new();
    let mut dash = false;
    for character in value.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            if dash && !slug.is_empty() {
                slug.push('-');
            }
            dash = false;
            slug.push(character);
        } else {
            dash = true;
        }
        if slug.len() >= 48 {
            break;
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        "group-project".to_string()
    } else {
        slug.to_string()
    }
}

#[derive(Debug, Deserialize)]
struct ScheduleQuery {
    #[serde(default)]
    workspace_id: String,
}

#[derive(Debug, Deserialize)]
struct ScheduleCreateRequest {
    #[serde(default)]
    workspace_id: String,
    chat_id: String,
    #[serde(default)]
    name: String,
    prompt: String,
    at: String,
    #[serde(default = "default_schedule_recurrence")]
    recurrence: String,
}

fn default_schedule_recurrence() -> String {
    "none".to_string()
}

// ---------------------------------------------------------------------------
// Automation parity routes (upstream experimental automation group).
// Stark envelope is `{data}` instead of Location.response.

async fn automation_store(state: &ServerState) -> Result<ScheduleStore, (StatusCode, Json<Value>)> {
    ScheduleStore::open(&state.harness_root)
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error.to_string()})),
            )
        })
}

async fn automation_create_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    let name = request
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if name.is_empty() {
        return bad_request("name is required".to_string()).into_response();
    }
    let Some(trigger) = request.get("trigger").cloned() else {
        return bad_request("trigger is required".to_string()).into_response();
    };
    if trigger.get("type").and_then(Value::as_str) == Some("event") {
        return bad_request(
            "Create or update an event automation from a tool call in a local session".to_string(),
        )
        .into_response();
    }
    if let Err(error) = stark_store::validate_trigger(&trigger) {
        return bad_request(error).into_response();
    }
    let Some(action) = request.get("action").or_else(|| request.get("do")).cloned() else {
        return bad_request("action is required".to_string()).into_response();
    };
    let session_id = request
        .get("sessionID")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let directory = request
        .get("directory")
        .and_then(Value::as_str)
        .filter(|d| !d.is_empty())
        .map(str::to_string);
    let (workspace_path, scope, model) = if !session_id.is_empty() {
        let chat = state.store.get_chat(&session_id).await.ok().flatten();
        let path = chat
            .as_ref()
            .and_then(|c| {
                c.get("workspacePath")
                    .or_else(|| c.get("workspace_path"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_default();
        let scope = chat
            .as_ref()
            .and_then(|c| {
                c.get("agentKey")
                    .or_else(|| c.get("agent_key"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "orchestrator".to_string());
        let model = chat
            .as_ref()
            .and_then(|c| c.get("model").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default();
        (path, scope, model)
    } else {
        (
            directory
                .clone()
                .unwrap_or_else(|| state.harness_root.to_string_lossy().to_string()),
            "orchestrator".to_string(),
            String::new(),
        )
    };
    let workspace_path = if !workspace_path.is_empty() {
        workspace_path
    } else {
        directory.unwrap_or_else(|| state.harness_root.to_string_lossy().to_string())
    };
    let workspace_id = stark_store::canonical_workspace_id(&workspace_path);
    let tz = trigger
        .get("tz")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(stark_store::resolve_local_tz);
    let now = chrono::Utc::now();
    let expires_at = match request.get("expires").and_then(Value::as_str) {
        Some(raw) => match stark_store::parse_automation_time(raw, &tz, now) {
            Some(parsed) => Some(parsed.to_rfc3339()),
            None => return bad_request(format!("invalid `expires` time: {raw}")).into_response(),
        },
        None => None,
    };
    if let Some(timeout) = request.get("timeout").and_then(Value::as_str)
        && stark_store::parse_duration_ms(timeout).is_none_or(|ms| ms <= 0)
    {
        return bad_request(format!("invalid `timeout` duration: {timeout}")).into_response();
    }
    let prompt = action
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let record = ScheduleRecord {
        chat_id: session_id,
        workspace_id,
        workspace_path,
        scope,
        model,
        name: name.to_string(),
        prompt,
        tz,
        expires_at,
        timeout: request
            .get("timeout")
            .and_then(Value::as_str)
            .map(str::to_string),
        state_json: request.get("state").map(|state| state.to_string()),
        ..Default::default()
    };
    let store = match automation_store(&state).await {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.create_automation(record, &trigger, &action).await {
        Ok(created) => Json(json!({"data": schedule_json(&created)})).into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

async fn automation_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let store = match automation_store(&state).await {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    let directory = query
        .get("directory")
        .map(|d| stark_store::canonical_workspace_id(d));
    let records = store
        .list_workspace(directory.as_deref().unwrap_or(""))
        .await;
    match records {
        Ok(records) => Json(json!({
            "data": records.iter().map(schedule_json).collect::<Vec<_>>()
        }))
        .into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

async fn automation_get_handler(
    State(state): State<ServerState>,
    Path(id): Path<String>,
) -> Response {
    let store = match automation_store(&state).await {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.get(&id).await {
        Ok(Some(record)) => Json(json!({"data": schedule_json(&record)})).into_response(),
        Ok(None) => not_found(format!("automation not found: {id}")).into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

async fn automation_update_handler(
    State(state): State<ServerState>,
    Path(id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    if request
        .get("trigger")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        == Some("event")
    {
        return bad_request(
            "Create or update an event automation from a tool call in a local session".to_string(),
        )
        .into_response();
    }
    let store = match automation_store(&state).await {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    let existing = match store.get(&id).await {
        Ok(Some(record)) => record,
        Ok(None) => return not_found(format!("automation not found: {id}")).into_response(),
        Err(error) => return bad_request(error.to_string()).into_response(),
    };
    let tz = existing.tz_name();
    let now = chrono::Utc::now();
    let expires: Option<Option<String>> = match request.get("expires") {
        Some(Value::Bool(false)) => Some(None),
        Some(Value::String(raw)) => match stark_store::parse_automation_time(raw, &tz, now) {
            Some(parsed) => Some(Some(parsed.to_rfc3339())),
            None => return bad_request(format!("invalid `expires` time: {raw}")).into_response(),
        },
        _ => None,
    };
    let timeout: Option<Option<String>> = match request.get("timeout") {
        Some(Value::Bool(false)) => Some(None),
        Some(Value::String(raw)) => Some(Some(raw.clone())),
        _ => None,
    };
    let state_json: Option<Option<String>> =
        request.get("state").map(|state| Some(state.to_string()));
    match store
        .update(
            &id,
            request.get("name").and_then(Value::as_str),
            request.get("trigger"),
            request.get("action").or_else(|| request.get("do")),
            expires,
            timeout,
            state_json,
            request
                .as_object()
                .is_some_and(|o| o.contains_key("expires")),
            None,
        )
        .await
    {
        Ok(Some(record)) => Json(json!({"data": schedule_json(&record)})).into_response(),
        Ok(None) => not_found(format!("automation not found: {id}")).into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

async fn automation_delete_handler(
    State(state): State<ServerState>,
    Path(id): Path<String>,
) -> Response {
    let store = match automation_store(&state).await {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.remove(&id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => not_found(format!("automation not found: {id}")).into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

async fn automation_pause_handler(
    State(state): State<ServerState>,
    Path(id): Path<String>,
) -> Response {
    let store = match automation_store(&state).await {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.pause(&id).await {
        Ok(Some(record)) => Json(json!({"data": schedule_json(&record)})).into_response(),
        Ok(None) => not_found(format!("automation not found: {id}")).into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

async fn automation_resume_handler(
    State(state): State<ServerState>,
    Path(id): Path<String>,
) -> Response {
    let store = match automation_store(&state).await {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.resume(&id).await {
        Ok(Some(record)) => Json(json!({"data": schedule_json(&record)})).into_response(),
        Ok(None) => not_found(format!("automation not found: {id}")).into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

async fn automation_run_handler(
    State(state): State<ServerState>,
    Path(id): Path<String>,
) -> Response {
    let store = match automation_store(&state).await {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.run_now(&id).await {
        Ok(Some(record)) => Json(json!({"data": schedule_json(&record)})).into_response(),
        Ok(None) => not_found(format!("automation not found: {id}")).into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Artifacts (upstream experimental artifacts group, local provider).

fn artifact_error_response(error: &stark_tools::artifacts::ArtifactError) -> Response {
    let (status, _tag) = error.http();
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut body = json!({"error": error.message()});
    if let stark_tools::artifacts::ArtifactError::Invalid { field, .. } = error {
        body["field"] = json!(field);
    }
    (code, Json(body)).into_response()
}

async fn artifact_providers_handler() -> Response {
    if !stark_tools::artifacts::enabled() {
        return artifact_error_response(&stark_tools::artifacts::ArtifactError::Disabled);
    }
    Json(json!({"data": stark_tools::artifacts::providers()})).into_response()
}

async fn artifact_list_route(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    match stark_tools::artifacts::list_artifacts(
        &state.store,
        query.get("sessionID").map(|s| s.as_str()),
        query.get("provider").map(|s| s.as_str()),
    )
    .await
    {
        Ok(items) => Json(json!({"data": items})).into_response(),
        Err(error) => artifact_error_response(&error),
    }
}

#[allow(clippy::result_large_err)]
fn artifact_files_from(
    value: &Value,
) -> Result<std::collections::BTreeMap<String, Vec<u8>>, Response> {
    let Some(object) = value.as_object() else {
        return Err(bad_request("files must be an object".to_string()).into_response());
    };
    let mut out: std::collections::BTreeMap<String, Vec<u8>> = Default::default();
    for (path, content) in object {
        let Some(text) = content.as_str() else {
            return Err(
                bad_request(format!("file '{path}' content must be a string")).into_response(),
            );
        };
        out.insert(path.clone(), text.as_bytes().to_vec());
    }
    Ok(out)
}

async fn artifact_create_route(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    if let Some(session_id) = request.get("sessionID").and_then(Value::as_str)
        && state
            .store
            .get_chat(session_id)
            .await
            .ok()
            .flatten()
            .is_none()
    {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    let Some(files_value) = request.get("files") else {
        return bad_request("files are required".to_string()).into_response();
    };
    let files = match artifact_files_from(files_value) {
        Ok(files) => files,
        Err(response) => return response,
    };
    let input = stark_tools::artifacts::CreateInput {
        title: request
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        files,
        entry: request
            .get("entry")
            .and_then(Value::as_str)
            .map(str::to_string),
        provider: request
            .get("provider")
            .and_then(Value::as_str)
            .map(str::to_string),
        visibility: request
            .get("visibility")
            .and_then(Value::as_str)
            .map(str::to_string),
        session_id: request
            .get("sessionID")
            .and_then(Value::as_str)
            .map(str::to_string),
        directory: state.harness_root.to_string_lossy().to_string(),
    };
    match stark_tools::artifacts::create_artifact(&state.store, &state.harness_root, input).await {
        Ok(info) => Json(json!({"data": info})).into_response(),
        Err(error) => artifact_error_response(&error),
    }
}

async fn artifact_get_route(
    State(state): State<ServerState>,
    Path(artifact_id): Path<String>,
) -> Response {
    match stark_tools::artifacts::get_artifact(&state.store, &state.harness_root, &artifact_id)
        .await
    {
        Ok(content) => Json(json!({"data": content})).into_response(),
        Err(error) => artifact_error_response(&error),
    }
}

async fn artifact_update_route(
    State(state): State<ServerState>,
    Path(artifact_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    if let Some(session_id) = request.get("sessionID").and_then(Value::as_str)
        && state
            .store
            .get_chat(session_id)
            .await
            .ok()
            .flatten()
            .is_none()
    {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    let Some(files_value) = request.get("files") else {
        return bad_request("files are required".to_string()).into_response();
    };
    let files = match artifact_files_from(files_value) {
        Ok(files) => files,
        Err(response) => return response,
    };
    let input = stark_tools::artifacts::UpdateInput {
        title: request
            .get("title")
            .and_then(Value::as_str)
            .map(str::to_string),
        files,
        entry: request
            .get("entry")
            .and_then(Value::as_str)
            .map(str::to_string),
        session_id: request
            .get("sessionID")
            .and_then(Value::as_str)
            .map(str::to_string),
        // REST updates preserve omitted files like upstream's
        // non-complete update (only directory tool updates are complete).
        complete: false,
    };
    match stark_tools::artifacts::update_artifact(
        &state.store,
        &state.harness_root,
        &artifact_id,
        input,
    )
    .await
    {
        Ok(info) => Json(json!({"data": info})).into_response(),
        Err(error) => artifact_error_response(&error),
    }
}

async fn artifact_delete_route(
    State(state): State<ServerState>,
    Path(artifact_id): Path<String>,
) -> Response {
    match stark_tools::artifacts::remove_artifact(&state.store, &state.harness_root, &artifact_id)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => artifact_error_response(&error),
    }
}

async fn artifact_view_route(
    State(state): State<ServerState>,
    Path(artifact_id): Path<String>,
) -> Response {
    artifact_view_inner(&state, artifact_id, None).await
}

async fn artifact_view_wildcard_route(
    State(state): State<ServerState>,
    Path((artifact_id, path)): Path<(String, String)>,
) -> Response {
    artifact_view_inner(&state, artifact_id, Some(path)).await
}

async fn artifact_view_inner(
    state: &ServerState,
    artifact_id: String,
    subpath: Option<String>,
) -> Response {
    match stark_tools::artifacts::read_local_file(
        &state.store,
        &state.harness_root,
        &artifact_id,
        subpath.as_deref(),
    )
    .await
    {
        Ok((bytes, mime)) => ([(axum::http::header::CONTENT_TYPE, mime)], bytes).into_response(),
        Err(error) => artifact_error_response(&error),
    }
}

// ---------------------------------------------------------------------------
// Push (upstream experimental push group).

fn valid_device_id(id: &str) -> bool {
    let parts: Vec<&str> = id.split('-').collect();
    matches!(parts.len(), 5)
        && [8, 4, 4, 4, 12]
            .iter()
            .zip(parts.iter())
            .all(|(len, part)| {
                part.len() == *len
                    && part
                        .chars()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            })
}

#[allow(clippy::result_large_err)]
fn bell_from(value: &Value) -> Result<stark_core::push::Bell, Response> {
    serde_json::from_value(value.clone())
        .map_err(|error| bad_request(format!("invalid bell: {error}")).into_response())
}

fn push_error_response(error: &stark_core::push::PushError) -> Response {
    match error {
        stark_core::push::PushError::Invalid(reason) => bad_request(reason.clone()).into_response(),
        stark_core::push::PushError::NotFound(id) => {
            not_found(format!("No phone registered with ID {id}.")).into_response()
        }
    }
}

async fn push_get_handler(State(state): State<ServerState>) -> Response {
    Json(json!({"data": stark_core::push::info(&state.store).await})).into_response()
}

async fn push_device_register_handler(
    State(state): State<ServerState>,
    Path(device_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    if !valid_device_id(&device_id) {
        return bad_request(format!("invalid deviceID: {device_id}")).into_response();
    }
    match stark_core::push::register_device(&state.store, &device_id, &request).await {
        Ok(registered) => Json(json!({"data": registered})).into_response(),
        Err(error) => push_error_response(&error),
    }
}

async fn push_device_remove_handler(
    State(state): State<ServerState>,
    Path(device_id): Path<String>,
) -> Response {
    stark_core::push::remove_device(&state.store, &device_id).await;
    StatusCode::NO_CONTENT.into_response()
}

async fn push_device_update_handler(
    State(state): State<ServerState>,
    Path(device_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    match stark_core::push::update_device(&state.store, &device_id, &request).await {
        Ok(device) => Json(json!({"data": device})).into_response(),
        Err(error) => push_error_response(&error),
    }
}

async fn push_device_session_set_handler(
    State(state): State<ServerState>,
    Path((device_id, session_id)): Path<(String, String)>,
    Json(request): Json<Value>,
) -> Response {
    let bell = match bell_from(&request) {
        Ok(bell) => bell,
        Err(response) => return response,
    };
    match stark_core::push::set_device_bell(&state.store, &device_id, &session_id, bell).await {
        Ok(saved) => Json(json!({"data": saved})).into_response(),
        Err(error) => push_error_response(&error),
    }
}

async fn push_device_session_remove_handler(
    State(state): State<ServerState>,
    Path((device_id, session_id)): Path<(String, String)>,
) -> Response {
    match stark_core::push::remove_device_bell(&state.store, &device_id, &session_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => push_error_response(&error),
    }
}

async fn push_session_set_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let bell = match bell_from(&request) {
        Ok(bell) => bell,
        Err(response) => return response,
    };
    match stark_core::push::set_session_bell(&state.store, &session_id, bell).await {
        Ok(saved) => Json(json!({"data": saved})).into_response(),
        Err(error) => push_error_response(&error),
    }
}

async fn push_session_remove_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
) -> Response {
    stark_core::push::remove_session_bell(&state.store, &session_id).await;
    StatusCode::NO_CONTENT.into_response()
}

async fn push_settings_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    match stark_core::push::set_settings(&state.store, &request).await {
        Ok(saved) => Json(json!({"data": saved})).into_response(),
        Err(error) => push_error_response(&error),
    }
}

// ---------------------------------------------------------------------------
// Generate (upstream experimental generate group). Video has no Stark
// provider kind yet: routes resolve models and fail typed (documented
// divergence in docs/chat-event-contract.md).

fn generate_error_response(error: &stark_core::generate::GenerateError) -> Response {
    use stark_core::generate::GenerateError as G;
    let (tag, mut body) = match error {
        G::ModelNotFound {
            provider_id,
            model_id,
            message,
        } => (
            "ModelNotFoundError",
            json!({"providerID": provider_id, "modelID": model_id, "message": message}),
        ),
        G::Unsupported {
            provider_id,
            model_id,
            capability,
            message,
        } => (
            "UnsupportedModelError",
            json!({"providerID": provider_id, "modelID": model_id, "capability": capability, "message": message}),
        ),
        G::Invalid { message, field } => {
            let mut body = json!({"message": message});
            if let Some(field) = field {
                body["field"] = json!(field);
            }
            ("InvalidRequestError", body)
        }
        G::Provider {
            provider_id,
            message,
            status,
            retry_after_ms,
        } => {
            let mut body =
                json!({"providerID": provider_id, "reason": "provider", "message": message});
            if let Some(status) = status {
                body["status"] = json!(status);
            }
            if let Some(retry) = retry_after_ms {
                body["retryAfterMs"] = json!(retry);
            }
            ("ProviderRequestError", body)
        }
        G::Unavailable { message, service } => {
            let mut body = json!({"message": message});
            if let Some(service) = service {
                body["service"] = json!(service);
            }
            ("ServiceUnavailableError", body)
        }
    };
    body["_tag"] = json!(tag);
    (
        StatusCode::from_u16(error.http_status()).unwrap_or(StatusCode::BAD_REQUEST),
        Json(body),
    )
        .into_response()
}

fn generate_model_ref(request: &Value) -> Option<String> {
    request
        .get("model")
        .and_then(|model| {
            let provider = model.get("providerID").and_then(Value::as_str)?;
            let id = model.get("id").and_then(Value::as_str)?;
            let variant = model.get("variant").and_then(Value::as_str);
            Some(match variant {
                Some(variant) => format!("{provider}/{id}#{variant}"),
                None => format!("{provider}/{id}"),
            })
        })
        .or_else(|| {
            request
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
}

#[allow(clippy::result_large_err)]
fn generate_file_parts(value: Option<&Value>) -> Result<Vec<(Vec<u8>, String, String)>, Response> {
    let mut out: Vec<(Vec<u8>, String, String)> = Vec::new();
    let Some(items) = value.and_then(Value::as_array) else {
        return Ok(out);
    };
    for item in items {
        let data_b64 = item.get("data").and_then(Value::as_str).unwrap_or_default();
        let compact: String = data_b64.chars().filter(|c| !c.is_whitespace()).collect();
        let bytes =
            match base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &compact) {
                Ok(bytes) => bytes,
                Err(_) => {
                    return Err(bad_request("file data must be base64".to_string()).into_response());
                }
            };
        let mime = item
            .get("mime")
            .and_then(Value::as_str)
            .unwrap_or("application/octet-stream")
            .to_string();
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        out.push((bytes, mime, name));
    }
    Ok(out)
}

async fn generate_text_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    let prompt = request.get("prompt").and_then(Value::as_str).unwrap_or("");
    if prompt.trim().is_empty() {
        return bad_request("prompt is required".to_string()).into_response();
    }
    let model_ref = generate_model_ref(&request);
    match stark_core::generate::text(
        &state.harness_root,
        None,
        model_ref.as_deref(),
        None,
        prompt,
    )
    .await
    {
        Ok(text) => Json(json!({"data": {"text": text}})).into_response(),
        Err(error) => generate_error_response(&error),
    }
}

async fn generate_image_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    let prompt = request.get("prompt").and_then(Value::as_str).unwrap_or("");
    if prompt.trim().is_empty() {
        return bad_request("prompt is required".to_string()).into_response();
    }
    let images = match generate_file_parts(request.get("images")) {
        Ok(images) => images,
        Err(response) => return response,
    };
    let model_ref = generate_model_ref(&request);
    let n = request.get("n").and_then(Value::as_u64).unwrap_or(1) as u32;
    match stark_core::generate::image(
        &state.harness_root,
        None,
        model_ref.as_deref(),
        None,
        prompt,
        &images,
        n,
        request.get("aspect").and_then(Value::as_str),
        request.get("resolution").and_then(Value::as_str),
    )
    .await
    {
        Ok(result) => Json(json!({"data": result})).into_response(),
        Err(error) => generate_error_response(&error),
    }
}

async fn generate_transcription_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    let Some(audio) = request.get("audio") else {
        return bad_request("audio is required".to_string()).into_response();
    };
    let files = match generate_file_parts(Some(&json!([audio]))) {
        Ok(files) => files,
        Err(response) => return response,
    };
    let Some((bytes, mime, name)) = files.into_iter().next() else {
        return bad_request("audio is required".to_string()).into_response();
    };
    let filename = if name.is_empty() {
        "audio".to_string()
    } else {
        name
    };
    let model_ref = generate_model_ref(&request);
    match stark_core::generate::transcription(
        &state.harness_root,
        None,
        model_ref.as_deref(),
        None,
        &bytes,
        &filename,
        &mime,
        request.get("language").and_then(Value::as_str),
        request.get("prompt").and_then(Value::as_str),
    )
    .await
    {
        Ok(result) => Json(json!({"data": result})).into_response(),
        Err(error) => generate_error_response(&error),
    }
}

async fn generate_video_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    let model_ref = generate_model_ref(&request);
    match stark_core::generate::resolve_generate_model(
        &state.harness_root,
        None,
        "video",
        model_ref.as_deref(),
        None,
    ) {
        Ok(_) => generate_error_response(&stark_core::generate::GenerateError::Unavailable {
            message: "video generation has no Stark provider yet".to_string(),
            service: Some("video".to_string()),
        }),
        Err(error) => generate_error_response(&error),
    }
}

async fn generate_video_get_handler(Path(video_id): Path<String>) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "_tag": "VideoNotFoundError",
            "videoID": video_id,
            "message": format!("No video job with ID {video_id}"),
        })),
    )
        .into_response()
}

async fn generate_decisions_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    let Some(questions) = request.get("questions").and_then(Value::as_array).cloned() else {
        return bad_request("questions are required".to_string()).into_response();
    };
    if questions.is_empty() {
        return bad_request("questions must not be empty".to_string()).into_response();
    }
    let names: std::collections::HashSet<&str> = questions
        .iter()
        .filter_map(|q| q.get("name").and_then(Value::as_str))
        .collect();
    if names.len() != questions.len() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "_tag": "InvalidRequestError",
                "message": "Decision question names must be unique",
                "field": "questions",
            })),
        )
            .into_response();
    }
    let input_parts: Vec<Value> = request
        .get("input")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let model_ref = generate_model_ref(&request);
    match stark_core::generate::decisions(
        &state.harness_root,
        None,
        model_ref.as_deref(),
        None,
        &input_parts,
        &questions,
    )
    .await
    {
        Ok(result) => Json(json!({"data": result})).into_response(),
        Err(error) => generate_error_response(&error),
    }
}

async fn schedules_handler(
    State(state): State<ServerState>,
    Query(query): Query<ScheduleQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let store = ScheduleStore::open(&state.harness_root)
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error.to_string()})),
            )
        })?;
    let schedules = store
        .list("")
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error.to_string()})),
            )
        })?
        .into_iter()
        .filter(|record| query.workspace_id.is_empty() || record.workspace_id == query.workspace_id)
        .map(|record| schedule_json(&record))
        .collect::<Vec<_>>();
    Ok(Json(json!({"schedules": schedules})))
}

async fn create_schedule_handler(
    State(state): State<ServerState>,
    Json(request): Json<ScheduleCreateRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let recurrence = request.recurrence.trim().to_lowercase();
    if !matches!(recurrence.as_str(), "none" | "daily" | "weekly" | "monthly") {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "recurrence must be none, daily, weekly, or monthly"})),
        ));
    }
    let chat_id = request.chat_id.trim();
    if chat_id.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "chat_id is required"})),
        ));
    }
    let workspace_id = state
        .store
        .chat_workspace_id(chat_id)
        .await
        .map_err(|error| {
            (
                StatusCode::NOT_FOUND,
                Json(json!({"error": error.to_string()})),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "Chat not found"})),
            )
        })?;
    if !request.workspace_id.trim().is_empty() && request.workspace_id != workspace_id {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Chat does not belong to that workspace"})),
        ));
    }
    if request.prompt.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "prompt is required"})),
        ));
    }
    let chat = state
        .store
        .get_chat(chat_id)
        .await
        .map_err(|error| {
            (
                StatusCode::NOT_FOUND,
                Json(json!({"error": error.to_string()})),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "Chat not found"})),
            )
        })?;
    let Some(at) = parse_schedule_time(&request.at) else {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "at must be an ISO timestamp or HH:MM"})),
        ));
    };
    let workspace_path = state
        .store
        .chat_workspace_path(chat_id)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let record = ScheduleRecord {
        id: String::new(),
        chat_id: chat_id.to_string(),
        workspace_id,
        workspace_path,
        scope: "orchestrator".to_string(),
        role: Some("Orchestrator".to_string()),
        model: chat["model"]
            .as_str()
            .unwrap_or("Automatic Fallback")
            .to_string(),
        temperature: 0.0,
        name: if request.name.trim().is_empty() {
            "Scheduled task".to_string()
        } else {
            request.name.trim().to_string()
        },
        prompt: request.prompt.trim().to_string(),
        next_run_at: at.to_rfc3339(),
        recurrence,
        status: "scheduled".to_string(),
        ..Default::default()
    };
    let store = ScheduleStore::open(&state.harness_root)
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error.to_string()})),
            )
        })?;
    let record = store.create(record).await.map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": error.to_string()})),
        )
    })?;
    Ok(Json(schedule_json(&record)))
}

async fn delete_schedule_handler(
    State(state): State<ServerState>,
    Path(schedule_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let store = ScheduleStore::open(&state.harness_root)
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error.to_string()})),
            )
        })?;
    let cancelled = store.cancel(&schedule_id).await.map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": error.to_string()})),
        )
    })?;
    if !cancelled {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Schedule not found"})),
        ));
    }
    Ok(Json(
        json!({"ok": true, "id": schedule_id, "status": "cancelled"}),
    ))
}

#[derive(Debug, Deserialize)]
struct GroupQuery {
    #[serde(default)]
    workspace_id: String,
}

async fn groups_handler(
    State(state): State<ServerState>,
    Query(query): Query<GroupQuery>,
) -> Json<Value> {
    let scoped =
        !query.workspace_id.is_empty() && state.registry.get(&query.workspace_id).is_some();
    let projects = state.groups.list().await;
    let projects = if scoped {
        projects
            .into_iter()
            .filter(|project| {
                project["origin_workspace_id"].as_str() == Some(query.workspace_id.as_str())
            })
            .collect()
    } else {
        projects
    };
    Json(json!({"projects": projects, "scoped": scoped}))
}

async fn group_handler(
    State(state): State<ServerState>,
    Path(project_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let mut detail = state
        .groups
        .detail(&project_id, 200)
        .await
        .map_err(group_error)?;
    if detail["workspace_path"]
        .as_str()
        .is_none_or(|value| value.trim().is_empty())
        && let Some(origin) = detail["project"]["origin_workspace_id"].as_str()
        && let Some(workspace) = state.registry.get(origin)
        && FsPath::new(&workspace.path).is_dir()
    {
        let _ = state
            .groups
            .set_workspace_path(&project_id, &workspace.path)
            .await;
        detail["workspace_path"] = json!(workspace.path);
        detail["project"]["workspace_path"] = json!(workspace.path);
    }
    let workspace = detail["workspace_path"].as_str().unwrap_or("");
    detail["workspace_missing"] =
        json!(workspace.trim().is_empty() || !FsPath::new(workspace).is_dir());
    Ok(Json(detail))
}

#[derive(Debug, Deserialize)]
struct GroupUpdateRequest {
    #[serde(default)]
    op: String,
    #[serde(default)]
    params: Value,
}

async fn group_update_handler(
    State(state): State<ServerState>,
    Path(project_id): Path<String>,
    Json(request): Json<GroupUpdateRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if matches!(request.op.as_str(), "stop" | "close") {
        for chat_id in state
            .groups
            .active_chats(&project_id)
            .await
            .unwrap_or_default()
        {
            state.runs.cancel(&chat_id);
        }
    }
    state
        .groups
        .update(&project_id, &request.op, &request.params)
        .await
        .map(Json)
        .map_err(group_error)
}

async fn group_patch_handler(
    State(state): State<ServerState>,
    Path(project_id): Path<String>,
    Json(params): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    state
        .groups
        .update(&project_id, "set_settings", &params)
        .await
        .map(Json)
        .map_err(group_error)
}

async fn group_delete_handler(
    State(state): State<ServerState>,
    Path(project_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    for chat_id in state
        .groups
        .active_chats(&project_id)
        .await
        .unwrap_or_default()
    {
        state.runs.cancel(&chat_id);
    }
    let _ = state.groups.update(&project_id, "stop", &json!({})).await;
    state
        .groups
        .trash(&project_id)
        .await
        .map(Json)
        .map_err(group_error)
}

async fn group_start_handler(
    State(state): State<ServerState>,
    Path(project_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    state
        .groups
        .update(&project_id, "start", &json!({}))
        .await
        .map(Json)
        .map_err(group_error)
}

async fn group_pause_handler(
    State(state): State<ServerState>,
    Path(project_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    state
        .groups
        .update(&project_id, "pause", &json!({}))
        .await
        .map(Json)
        .map_err(group_error)
}

async fn group_stop_handler(
    State(state): State<ServerState>,
    Path(project_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    for chat_id in state
        .groups
        .active_chats(&project_id)
        .await
        .unwrap_or_default()
    {
        state.runs.cancel(&chat_id);
    }
    state
        .groups
        .update(&project_id, "stop", &json!({}))
        .await
        .map(Json)
        .map_err(group_error)
}

async fn group_close_handler(
    State(state): State<ServerState>,
    Path(project_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    for chat_id in state
        .groups
        .active_chats(&project_id)
        .await
        .unwrap_or_default()
    {
        state.runs.cancel(&chat_id);
    }
    state
        .groups
        .update(&project_id, "close", &json!({}))
        .await
        .map(Json)
        .map_err(group_error)
}

async fn group_restart_handler(
    State(state): State<ServerState>,
    Path(project_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let detail = state
        .groups
        .start_next_cycle(&project_id)
        .await
        .map_err(group_error)?;
    Ok(Json(json!({"ok": true, "project": detail})))
}

async fn group_plan_handler(
    State(state): State<ServerState>,
    Path(project_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    state
        .groups
        .set_planning(&project_id)
        .await
        .map_err(group_error)?;
    Ok(Json(json!({"ok": true, "status": "planning"})))
}

async fn group_approve_plan_handler(
    State(state): State<ServerState>,
    Path(project_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    state
        .groups
        .approve_plan(&project_id)
        .await
        .map_err(group_error)?;
    Ok(Json(json!({"ok": true, "status": "running"})))
}

#[derive(Debug, Deserialize)]
struct GroupMessageRequest {
    #[serde(default)]
    body: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    to: Value,
    #[serde(default)]
    target: Value,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    intent: String,
    #[serde(default)]
    reply_all: bool,
    #[serde(default)]
    item_id: Option<String>,
    #[serde(default)]
    reply_to: Option<i64>,
}

fn message_targets(value: &Value) -> Vec<String> {
    match value {
        Value::Array(values) => values
            .iter()
            .filter_map(Value::as_str)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect(),
        Value::String(value) => {
            let value = value.trim();
            if value.is_empty() {
                Vec::new()
            } else {
                vec![value.to_string()]
            }
        }
        _ => Vec::new(),
    }
}

/// Owner commands that should start a parked plan instead of waking the
/// supervisor for another status message. Keep this deliberately exact so
/// "let's start with the landing page" remains normal conversation.
fn owner_start_command(body: &str) -> bool {
    let normalized = body
        .trim()
        .trim_matches(|character: char| matches!(character, '"' | '\'' | '“' | '”' | '‘' | '’'))
        .trim_end_matches(&['.', '!', '?', ',', ';', ':'][..])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    matches!(
        normalized.as_str(),
        "start"
            | "begin"
            | "go"
            | "approve"
            | "run it"
            | "start team"
            | "start the team"
            | "approve plan"
            | "approve and start"
            | "approve & start"
            | "lets go"
            | "let's go"
            | "let us go"
    )
}

async fn group_message_handler(
    State(state): State<ServerState>,
    Path(project_id): Path<String>,
    Json(request): Json<GroupMessageRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let body = [request.body, request.content, request.message]
        .into_iter()
        .find(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "message needs a non-empty body"})),
            )
        })?;
    let mut to = message_targets(&request.to);
    if to.is_empty() {
        to = message_targets(&request.target);
    }
    if to.is_empty() {
        to.push("all".to_string());
    }
    let kind = if request.kind.trim().is_empty() {
        "note"
    } else {
        request.kind.trim()
    };
    let intent = if request.intent.trim().is_empty() {
        "ask"
    } else {
        request.intent.trim()
    };
    let mut started = false;
    if owner_start_command(&body) {
        let status = state
            .groups
            .detail(&project_id, 0)
            .await
            .ok()
            .and_then(|detail| detail["project"]["status"].as_str().map(str::to_string))
            .unwrap_or_default();
        if matches!(status.as_str(), "plan_ready" | "paused" | "scheduled") {
            // An explicit owner "start" means run now, even when the project
            // had a future schedule. The banner keeps the scheduled approval
            // path.
            state
                .groups
                .update(&project_id, "start", &json!({}))
                .await
                .map_err(group_error)?;
            started = true;
        }
    }
    let seq = state
        .groups
        .send_addressed(stark_store::NewGroupMessage {
            project_id: &project_id,
            body: &body,
            to: &to,
            kind,
            intent: if started { "inform" } else { intent },
            from_kind: "owner",
            from_member_id: None,
            from_label: "owner",
            item_id: request.item_id.as_deref(),
            run_id: None,
            reply_to: request.reply_to,
            reply_all: request.reply_all,
            deliver: !started,
        })
        .await
        .map_err(group_error)?;
    if started {
        // Starting the team is the answer. Do not also wake the supervisor
        // for a duplicate "starting" reply.
        return Ok(Json(
            json!({"ok": true, "seq": seq, "to": to, "started": true}),
        ));
    }
    // Active runs get the message immediately. Idle recipients are woken by
    // the group loop; queued item work sees it at its next turn.
    let detail = state.groups.detail(&project_id, 0).await.ok();
    let members: Vec<Value> = detail
        .as_ref()
        .and_then(|detail| detail["members"].as_array().cloned())
        .unwrap_or_default();
    let everyone = to.iter().any(|target| {
        matches!(
            target.to_ascii_lowercase().as_str(),
            "all" | "everyone" | "team" | "group" | "@all" | "@everyone"
        )
    });
    let supervisor_target = to.iter().any(|target| {
        matches!(
            target.to_ascii_lowercase().as_str(),
            "supervisor" | "stark" | "orchestrator" | "planner" | "@orchestrator"
        )
    });
    let mut target_members: HashSet<String> = HashSet::new();
    let mut target_supervisor = supervisor_target || everyone;
    for target in &to {
        let needle = target.trim_start_matches('@').to_ascii_lowercase();
        if matches!(
            needle.as_str(),
            "all" | "everyone" | "team" | "group" | "owner" | "human" | "you" | "user"
        ) {
            continue;
        }
        if matches!(
            needle.as_str(),
            "supervisor" | "stark" | "orchestrator" | "planner"
        ) {
            target_supervisor = true;
            continue;
        }
        for member in &members {
            let matches = ["id", "display", "agent_key"]
                .iter()
                .filter_map(|key| member.get(*key).and_then(Value::as_str))
                .any(|value| value.eq_ignore_ascii_case(&needle));
            if matches && let Some(id) = member.get("id").and_then(Value::as_str) {
                target_members.insert(id.to_string());
            }
        }
    }
    if everyone {
        target_members = members
            .iter()
            .filter_map(|member| member.get("id").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
        target_supervisor = true;
    }
    let active = state
        .groups
        .active_runs(&project_id)
        .await
        .unwrap_or_default();
    for run in active {
        let Some(chat_id) = run["chat_id"].as_str() else {
            continue;
        };
        let kind = run["kind"].as_str().unwrap_or("item");
        let member_id = run["member_id"].as_str().unwrap_or("");
        let supervisor_run = matches!(kind, "supervisor" | "standup");
        if (!supervisor_run && !target_members.contains(member_id))
            || (supervisor_run && !target_supervisor)
        {
            continue;
        }
        state.runs.steer(
            chat_id,
            RunInput {
                id: format!("group-live-{seq}-{chat_id}"),
                text: format!("[Group message from owner → {}]\n{body}", to.join(", ")),
                images: Vec::new(),
            },
        );
    }
    Ok(Json(json!({"ok": true, "seq": seq, "to": to})))
}

async fn group_runs_handler(
    State(state): State<ServerState>,
    Path(project_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let detail = state
        .groups
        .detail(&project_id, 0)
        .await
        .map_err(group_error)?;
    Ok(Json(
        json!({"runs": detail["runs"], "usage": detail["usage"]}),
    ))
}

async fn group_trash_handler(State(state): State<ServerState>) -> Json<Value> {
    Json(json!({"projects": state.groups.trash_list().await}))
}

async fn group_restore_handler(
    State(state): State<ServerState>,
    Path(folder): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    state
        .groups
        .restore(&folder)
        .await
        .map(Json)
        .map_err(group_error)
}

async fn group_permanent_delete_handler(
    State(state): State<ServerState>,
    Path(folder): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    state
        .groups
        .permanent_delete(&folder)
        .await
        .map_err(group_error)?;
    Ok(Json(json!({"ok": true, "deleted": folder})))
}

#[derive(Debug, Deserialize)]
struct GroupApprovalRequest {
    #[serde(default)]
    grant: bool,
    #[serde(default)]
    note: String,
}

async fn group_approval_handler(
    State(state): State<ServerState>,
    Path((project_id, item_id)): Path<(String, String)>,
    Json(request): Json<GroupApprovalRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    state
        .groups
        .approval(&project_id, &item_id, request.grant, &request.note)
        .await
        .map(Json)
        .map_err(group_error)
}

fn group_error(error: String) -> (StatusCode, Json<Value>) {
    let status =
        if error.to_lowercase().contains("unknown") || error.to_lowercase().contains("not found") {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::BAD_REQUEST
        };
    (status, Json(json!({"error": error})))
}

async fn canvas_status_handler(
    State(state): State<ServerState>,
    Path(chat_id): Path<String>,
) -> Json<Value> {
    let Ok(store) = CanvasStore::open(&state.harness_root).await else {
        return Json(json!({"active": false, "watch": null}));
    };
    match store.active_watch(&chat_id).await {
        Ok(Some(watch)) => Json(json!({"active": true, "watch": watch})),
        _ => Json(json!({"active": false, "watch": null})),
    }
}

fn valid_note_scope(scope_type: &str, scope_id: &str) -> bool {
    matches!(scope_type, "chat" | "group") && !scope_id.trim().is_empty()
}

async fn list_notes_handler(
    State(state): State<ServerState>,
    Path((scope_type, scope_id)): Path<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !valid_note_scope(&scope_type, &scope_id) {
        return Err(bad_request("invalid scope"));
    }
    let notes = state.store.list_notes(&scope_type, &scope_id).await;
    Ok(Json(json!({"notes": notes})))
}

#[derive(Debug, Deserialize)]
struct NoteCreateRequest {
    #[serde(default = "default_note_scope")]
    scope_type: String,
    #[serde(default)]
    scope_id: String,
    #[serde(default = "default_note_title")]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    todos: Value,
}

fn default_note_scope() -> String {
    "chat".to_string()
}

fn default_note_title() -> String {
    "Note".to_string()
}

async fn create_note_handler(
    State(state): State<ServerState>,
    Json(request): Json<NoteCreateRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !valid_note_scope(&request.scope_type, &request.scope_id) {
        return Err(bad_request("invalid scope"));
    }
    let note = state
        .store
        .create_note(
            &request.scope_type,
            &request.scope_id,
            &request.title,
            &request.body,
            &request.todos,
        )
        .await
        .map_err(|error| bad_request(error.to_string()))?;
    Ok(Json(note))
}

#[derive(Debug, Deserialize)]
struct NoteUpdateRequest {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    todos: Option<Value>,
}

async fn update_note_handler(
    State(state): State<ServerState>,
    Path(note_id): Path<String>,
    Json(request): Json<NoteUpdateRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let note = state
        .store
        .update_note(
            &note_id,
            request.title.as_deref(),
            request.body.as_deref(),
            request.todos.as_ref(),
        )
        .await
        .map_err(|error| bad_request(error.to_string()))?;
    match note {
        Some(note) => Ok(Json(note)),
        None => Err(not_found("note not found")),
    }
}

async fn delete_note_handler(
    State(state): State<ServerState>,
    Path(note_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let deleted = state
        .store
        .delete_note(&note_id)
        .await
        .map_err(|error| bad_request(error.to_string()))?;
    if deleted {
        Ok(Json(json!({"ok": true})))
    } else {
        Err(not_found("note not found"))
    }
}

fn workspace_record_or_404(
    state: &ServerState,
    workspace_id: &str,
) -> Result<stark_store::WorkspaceRecord, (StatusCode, Json<Value>)> {
    state.registry.get(workspace_id).ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("unknown workspace '{workspace_id}'")})),
        )
    })
}

async fn workspace_agent_binding_handler(
    State(state): State<ServerState>,
    Path(workspace_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let workspace = workspace_record_or_404(&state, &workspace_id)?;
    let key = workspace_binding_key(FsPath::new(&workspace.path));
    let agent_key = state
        .store
        .workspace_agent_binding(&key)
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error.to_string()})),
            )
        })?;
    Ok(Json(json!({
        "workspace_id": workspace.id,
        "workspace_path": workspace.path,
        "agent_key": agent_key,
    })))
}

#[derive(Debug, Deserialize)]
struct AgentBindingRequest {
    #[serde(default, alias = "agent")]
    agent_key: String,
}

async fn set_workspace_agent_binding_handler(
    State(state): State<ServerState>,
    Path(workspace_id): Path<String>,
    Json(request): Json<AgentBindingRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let workspace = workspace_record_or_404(&state, &workspace_id)?;
    let registry = agent_registry(&state);
    let requested = request.agent_key.trim();
    let Some(canonical) = registry.canonical_key(requested) else {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("unknown agent '{requested}'")})),
        ));
    };
    let key = workspace_binding_key(FsPath::new(&workspace.path));
    state
        .store
        .set_workspace_agent_binding(&key, &canonical)
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error.to_string()})),
            )
        })?;
    let _ = state
        .store
        .record_audit(
            None,
            None,
            "agent_binding_set",
            Some(&canonical),
            Some(&workspace.path),
            &json!({"workspace_id": workspace.id}),
        )
        .await;
    Ok(Json(json!({
        "ok": true,
        "workspace_id": workspace.id,
        "workspace_path": workspace.path,
        "agent_key": canonical,
    })))
}

async fn clear_workspace_agent_binding_handler(
    State(state): State<ServerState>,
    Path(workspace_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let workspace = workspace_record_or_404(&state, &workspace_id)?;
    let key = workspace_binding_key(FsPath::new(&workspace.path));
    state
        .store
        .clear_workspace_agent_binding(&key)
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error.to_string()})),
            )
        })?;
    let _ = state
        .store
        .record_audit(
            None,
            None,
            "agent_binding_cleared",
            None,
            Some(&workspace.path),
            &json!({"workspace_id": workspace.id}),
        )
        .await;
    Ok(Json(json!({
        "ok": true,
        "workspace_id": workspace.id,
        "workspace_path": workspace.path,
        "agent_key": null,
    })))
}

async fn workspace_handler(
    State(state): State<ServerState>,
    Path(workspace_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let canonical = stark_store::canonical_workspace_id(&workspace_id);
    let Some(record) = state.registry.get(&canonical) else {
        return Err(not_found("workspace not found"));
    };
    let (chat_count, updated_at) = state.store.chat_stats(&record.id).await;
    Ok(Json(json!({
        "id": record.id,
        "name": record.name,
        "path": record.path,
        "exists": std::path::Path::new(&record.path).is_dir(),
        "chatCount": chat_count,
        "addedAt": record.added_at,
        "updatedAt": if updated_at.is_empty() { record.added_at } else { updated_at },
        "isHarness": record.id == stark_store::HARNESS_WORKSPACE_ID,
        "agentKey": record.agent_key,
    })))
}

const FILE_SKIP_DIRS: [&str; 15] = [
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "venv",
    "venv312",
    ".venv",
    "__pycache__",
    ".pytest_cache",
    ".ruff_cache",
    ".agent-memory",
    ".deep_agents",
    "dist",
    "build",
    ".next",
];

const FILE_MAX_SIZE: u64 = 5 * 1024 * 1024;
const FILE_PREVIEW_MAX: u64 = 200 * 1024;

#[derive(Debug, Deserialize)]
struct FilesQuery {
    max_depth: Option<usize>,
}

async fn workspace_files_handler(
    State(state): State<ServerState>,
    Path(workspace_id): Path<String>,
    Query(query): Query<FilesQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let Some(path) = workspace_path(&state, &workspace_id) else {
        return Err(not_found("workspace not found"));
    };
    if path.is_empty() || !std::path::Path::new(&path).is_dir() {
        return Err(not_found("workspace folder not found"));
    }
    let max_depth = query.max_depth.unwrap_or(8).min(32);
    let files = tokio::task::spawn_blocking(move || list_files(&path, max_depth))
        .await
        .map_err(|error| bad_request(error.to_string()))?;
    Ok(Json(json!({"files": files})))
}

async fn workspace_file_handler(
    State(state): State<ServerState>,
    Path(workspace_id): Path<String>,
    Query(query): Query<FileQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let Some(root) = workspace_path(&state, &workspace_id) else {
        return Err(not_found("workspace not found"));
    };
    if root.is_empty() {
        return Err(not_found("workspace folder not found"));
    }
    let file_path = query.path.unwrap_or_default();
    match tokio::task::spawn_blocking(move || read_file(&root, &file_path)).await {
        Ok(Ok(content)) => Ok(Json(content)),
        Ok(Err((status, message))) => Err((status, Json(json!({"error": message})))),
        Err(error) => Err(bad_request(error.to_string())),
    }
}

#[derive(Debug, Deserialize)]
struct FileQuery {
    path: Option<String>,
}

fn list_files(root: &str, max_depth: usize) -> Vec<Value> {
    let root = std::path::Path::new(root);
    let mut files = Vec::new();
    walk_files(root, 0, max_depth, "", &mut files);

    files.sort_by(|left, right| {
        let left_dir = left["type"] == "dir";
        let right_dir = right["type"] == "dir";
        right_dir.cmp(&left_dir).then_with(|| {
            left["path"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .cmp(&right["path"].as_str().unwrap_or("").to_lowercase())
        })
    });
    files
}

fn walk_files(
    dir: &std::path::Path,
    depth: usize,
    max_depth: usize,
    prefix: &str,
    out: &mut Vec<Value>,
) {
    if depth > max_depth {
        return;
    }
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    entries.sort_by_key(|entry| entry.file_name().to_string_lossy().to_lowercase());

    for entry in entries {
        let name = entry.file_name().to_string_lossy().to_string();
        if FILE_SKIP_DIRS.contains(&name.as_str()) {
            continue;
        }
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let full = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_dir() {
            out.push(json!({"name": name, "path": rel, "type": "dir"}));
            walk_files(&full, depth + 1, max_depth, &rel, out);
        } else if metadata.is_file() {
            if metadata.len() > FILE_MAX_SIZE {
                continue;
            }
            out.push(json!({
                "name": name,
                "path": rel,
                "type": "file",
                "size": metadata.len(),
            }));
        }
    }
}

fn read_file(root: &str, requested: &str) -> Result<Value, (StatusCode, String)> {
    let root = std::fs::canonicalize(root).map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            "Workspace folder not found".to_string(),
        )
    })?;
    let candidate = std::fs::canonicalize(root.join(requested))
        .map_err(|_| (StatusCode::NOT_FOUND, "File not found".to_string()))?;
    if !candidate.starts_with(&root) {
        return Err((
            StatusCode::BAD_REQUEST,
            "Path outside workspace".to_string(),
        ));
    }
    if !candidate.is_file() {
        return Err((StatusCode::NOT_FOUND, "File not found".to_string()));
    }
    let metadata = std::fs::metadata(&candidate)
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    if metadata.len() > FILE_PREVIEW_MAX {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "File too large to preview".to_string(),
        ));
    }
    let bytes = std::fs::read(&candidate)
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    Ok(json!({
        "path": requested,
        "content": String::from_utf8_lossy(&bytes),
        "truncated": false,
    }))
}

fn attachment_note(harness_root: &std::path::Path, attachments: &[Value]) -> String {
    let roots: Vec<std::path::PathBuf> = [
        harness_root.join(".deep_agents").join("uploads"),
        harness_root.join(".deep_agents").join("live_screen"),
    ]
    .into_iter()
    .filter_map(|root| std::fs::canonicalize(root).ok())
    .collect();
    if roots.is_empty() {
        return String::new();
    }
    attachments
        .iter()
        .filter_map(|attachment| {
            let name = attachment.get("name").and_then(Value::as_str)?;
            let mime = attachment
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream");
            let size = attachment.get("size").and_then(Value::as_u64).unwrap_or(0);
            let path = attachment
                .get("path")
                .and_then(Value::as_str)
                .and_then(|path| std::fs::canonicalize(path).ok())
                .filter(|path| roots.iter().any(|root| path.starts_with(root)))?;
            Some(format!(
                "- {name} ({mime}, {size} bytes): {}",
                path.display()
            ))
        })
        .collect::<Vec<_>>()
        .join(
            "
",
        )
}

async fn subagents_handler(
    State(state): State<ServerState>,
    Path((workspace_id, chat_id)): Path<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if workspace_path(&state, &workspace_id).is_none() {
        return Err(not_found("workspace not found"));
    }
    let parent_id = match AgentStore::open(&state.harness_root).await {
        Ok(store) => store
            .by_chat(&chat_id)
            .await
            .ok()
            .flatten()
            .map(|agent| agent.id),
        Err(_) => None,
    };
    let subagents = if let Some(parent_id) = parent_id {
        match AgentStore::open(&state.harness_root).await {
            Ok(store) => store
                .list(Some(&parent_id))
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|agent| {
                    json!({
                        "child_id": agent.chat_id,
                        "agent_id": agent.id,
                        "name": agent.role,
                        "label": agent.nickname,
                        "status": agent.status,
                        "created": 0,
                        "parent_session": chat_id,
                    })
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    };
    Ok(Json(json!({"subagents": subagents})))
}

async fn subagent_handler(
    State(state): State<ServerState>,
    Path((workspace_id, child_id)): Path<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if workspace_path(&state, &workspace_id).is_none() {
        return Err(not_found("workspace not found"));
    }
    if !(child_id.starts_with("cont-")
        || child_id.starts_with("del-")
        || child_id.starts_with("child-"))
    {
        return Err(not_found("subagent session not found"));
    }
    let Some(chat) = state
        .store
        .get_chat(&child_id)
        .await
        .map_err(|error| bad_request(error.to_string()))?
    else {
        return Err(not_found("subagent session not found"));
    };
    let title = chat["title"].as_str().unwrap_or("Subagent").to_string();
    let live = match AgentStore::open(&state.harness_root).await {
        Ok(store) => store.by_chat(&child_id).await.ok().flatten().map(|agent| {
            json!({
                "child_id": child_id,
                "agent_id": agent.id,
                "name": agent.role,
                "label": agent.nickname,
                "status": agent.status,
                "report": agent.result,
                "created": 0,
                "parent_session": agent.parent_id,
            })
        }),
        Err(_) => None,
    }
    .unwrap_or_else(|| {
        json!({
            "child_id": child_id,
            "name": title,
            "label": title,
            "status": "idle",
            "created": 0,
            "parent_session": null,
        })
    });
    let entries: Vec<Value> = chat["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|message| message["metadata"]["isTrace"] != true)
        .map(|message| {
            let role = message["role"].as_str().unwrap_or("assistant");
            json!({
                "kind": if role == "user" { "user" } else if role == "tool" { "tool" } else { "assistant" },
                "content": message["content"],
                "toolName": message["metadata"]["toolName"],
                "isError": role == "error",
                "ts": 0,
            })
        })
        .collect();
    Ok(Json(json!({
        "info": live,
        "entries": entries,
    })))
}

const MAX_ATTACHMENTS: usize = 8;
const MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;

async fn upload_attachments_handler(
    State(state): State<ServerState>,
    Path((workspace_id, chat_id)): Path<(String, String)>,
    mut multipart: Multipart,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if workspace_path(&state, &workspace_id).is_none() {
        return Err(not_found("workspace not found"));
    }
    if state
        .store
        .get_chat(&chat_id)
        .await
        .ok()
        .flatten()
        .is_none()
    {
        return Err(not_found("chat not found"));
    }
    let Some(workspace_component) = safe_component(&workspace_id) else {
        return Err(bad_request("invalid workspace id"));
    };
    let Some(chat_component) = safe_component(&chat_id) else {
        return Err(bad_request("invalid chat id"));
    };

    let upload_dir = state
        .harness_root
        .join(".deep_agents")
        .join("uploads")
        .join(workspace_component)
        .join(chat_component);
    tokio::fs::create_dir_all(&upload_dir)
        .await
        .map_err(|error| bad_request(error.to_string()))?;

    let mut attachments = Vec::new();
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|error| bad_request(format!("invalid multipart upload: {error}")))?
    {
        if attachments.len() >= MAX_ATTACHMENTS {
            return Err(bad_request("A maximum of 8 files can be uploaded"));
        }
        let Some(raw_name) = field.file_name().map(str::to_string) else {
            continue;
        };
        let name = safe_filename(&raw_name);
        let mime = field
            .content_type()
            .unwrap_or("application/octet-stream")
            .to_string();
        let bytes = field
            .bytes()
            .await
            .map_err(|error| bad_request(format!("failed to read upload: {error}")))?;
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err(bad_request(format!("{name} is larger than 20 MB")));
        }

        let stored_name = format!("{}-{}", &Uuid::new_v4().simple().to_string()[..8], name);
        let target = upload_dir.join(&stored_name);
        tokio::fs::write(&target, &bytes)
            .await
            .map_err(|error| bad_request(error.to_string()))?;
        attachments.push(json!({
            "id": stored_name,
            "name": name,
            "type": mime,
            "size": bytes.len(),
            "path": target,
            "isImage": mime.starts_with("image/"),
        }));
    }

    if attachments.is_empty() {
        return Err(bad_request("no files uploaded"));
    }
    Ok(Json(json!({"attachments": attachments})))
}

fn attachment_mime(path: &std::path::Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "ogg" | "oga" => "audio/ogg",
        "webm" => "audio/webm",
        "flac" => "audio/flac",
        "pdf" => "application/pdf",
        "txt" | "md" | "log" => "text/plain; charset=utf-8",
        "json" => "application/json",
        "csv" => "text/csv; charset=utf-8",
        "mp4" => "video/mp4",
        _ => "application/octet-stream",
    }
}

fn safe_attachment_component(value: &str) -> Option<&str> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.contains(['/', '\\'])
        || value.chars().any(char::is_control)
    {
        return None;
    }
    Some(value)
}

/// Resolve one uploaded attachment inside the chat's upload directory. Both
/// the raw download and the document preview use it, so path traversal and
/// chat ownership are checked in exactly one place.
async fn resolve_attachment(
    state: &ServerState,
    workspace_id: &str,
    chat_id: &str,
    attachment_id: &str,
) -> Result<std::path::PathBuf, (StatusCode, Json<Value>)> {
    if workspace_path(state, workspace_id).is_none() {
        return Err(not_found("workspace not found"));
    }
    if state.store.get_chat(chat_id).await.ok().flatten().is_none() {
        return Err(not_found("chat not found"));
    }
    let Some(workspace_component) = safe_component(workspace_id) else {
        return Err(bad_request("invalid workspace id"));
    };
    let Some(chat_component) = safe_component(chat_id) else {
        return Err(bad_request("invalid chat id"));
    };
    let Some(name) = safe_attachment_component(attachment_id) else {
        return Err(bad_request("invalid attachment id"));
    };
    let upload_dir = state
        .harness_root
        .join(".deep_agents")
        .join("uploads")
        .join(workspace_component)
        .join(chat_component);
    let Ok(canonical_dir) = tokio::fs::canonicalize(&upload_dir).await else {
        return Err(not_found("attachment not found"));
    };
    let path = upload_dir.join(name);
    let Ok(canonical_path) = tokio::fs::canonicalize(&path).await else {
        return Err(not_found("attachment not found"));
    };
    if !canonical_path.starts_with(&canonical_dir) {
        return Err(not_found("attachment not found"));
    }
    Ok(canonical_path)
}

async fn attachment_preview_handler(
    State(state): State<ServerState>,
    Path((workspace_id, chat_id, attachment_id)): Path<(String, String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let path = resolve_attachment(&state, &workspace_id, &chat_id, &attachment_id).await?;
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("attachment")
        .to_string();
    let mime = attachment_mime(&path).to_string();
    let path_for_preview = path.clone();
    let preview =
        tokio::task::spawn_blocking(move || stark_tools::preview_document(&path_for_preview))
            .await
            .map_err(|error| bad_request(error.to_string()))?
            .map_err(bad_request)?;
    let mut preview = preview;
    if let Some(object) = preview.as_object_mut() {
        object.insert("name".to_string(), Value::String(name));
        object.insert("mime".to_string(), Value::String(mime));
    }
    Ok(Json(preview))
}

async fn attachment_handler(
    State(state): State<ServerState>,
    Path((workspace_id, chat_id, attachment_id)): Path<(String, String, String)>,
) -> Result<Response, (StatusCode, Json<Value>)> {
    let canonical_path =
        resolve_attachment(&state, &workspace_id, &chat_id, &attachment_id).await?;
    let name = attachment_id.as_str();
    let bytes = tokio::fs::read(&canonical_path)
        .await
        .map_err(|error| bad_request(error.to_string()))?;
    let mime = attachment_mime(&canonical_path);
    let inline = mime.starts_with("image/")
        || mime.starts_with("audio/")
        || mime.starts_with("video/")
        || mime == "application/pdf";
    let fallback_name: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_graphic() && !matches!(character, '"' | '\\') {
                character
            } else {
                '_'
            }
        })
        .collect();
    let disposition = format!(
        "{}; filename=\"{}\"",
        if inline { "inline" } else { "attachment" },
        fallback_name
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::CACHE_CONTROL, "private, max-age=3600")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from(bytes))
        .map_err(|error| bad_request(error.to_string()))
}

fn safe_component(value: &str) -> Option<&str> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.chars().any(|character| {
            !(character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.'))
        })
    {
        return None;
    }
    Some(value)
}

fn safe_filename(value: &str) -> String {
    let base = value
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("attachment")
        .trim();
    let cleaned: String = base
        .chars()
        .map(|character| {
            if character.is_control() {
                '_'
            } else {
                character
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "attachment".to_string()
    } else {
        cleaned
    }
}

#[derive(Debug, Deserialize)]
struct RewindRequest {
    #[serde(default)]
    message_id: String,
    #[serde(default)]
    restore_files: Option<bool>,
    #[serde(default)]
    force: bool,
}

#[derive(Debug, Deserialize, Default)]
struct ForkRequest {
    #[serde(default)]
    title: String,
    /// Fork before this message, keeping the history above it. Absent copies
    /// the whole chat.
    #[serde(default)]
    before: String,
}

async fn fork_chat_handler(
    State(state): State<ServerState>,
    Path((workspace_id, chat_id)): Path<(String, String)>,
    Json(request): Json<ForkRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let Some(workspace) = workspace_path(&state, &workspace_id) else {
        return Err(not_found("workspace not found"));
    };
    if state.runs.is_running(&chat_id) {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "This chat is still running. Stop it before forking."})),
        ));
    }
    let chat = state
        .store
        .fork_chat(
            &workspace_id,
            &workspace,
            &chat_id,
            &request.title,
            Some(request.before.as_str()).filter(|before| !before.trim().is_empty()),
        )
        .await
        .map_err(|error| bad_request(error.to_string()))?;
    if let Some(id) = chat
        .get("id")
        .or_else(|| chat.get("chat_id"))
        .and_then(Value::as_str)
    {
        stark_core::plugins::admit_fork_notice(&state.store, id).await;
        let _ = state.store.sync_blob_refs_from_rollout(id).await;
    }
    Ok(Json(chat))
}

async fn rewind_chat_handler(
    State(state): State<ServerState>,
    Path((workspace_id, chat_id)): Path<(String, String)>,
    Json(request): Json<RewindRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let Some(workspace) = workspace_path(&state, &workspace_id) else {
        return Err(not_found("workspace not found"));
    };
    if request.message_id.is_empty() {
        return Err(bad_request("message_id is required"));
    }
    // Rewinding is allowed while a run is active: stop it first, give the
    // run task a moment to persist its aborted tail, then truncate. The wait
    // prevents the aborted marker from landing after the rewind and making
    // the message reappear.
    if state.runs.is_running(&chat_id) || stark_core::child_run_active(&chat_id) {
        state.runs.cancel(&chat_id);
        stark_core::cancel_child_run(&chat_id);
        for _ in 0..40 {
            if !state.runs.is_running(&chat_id) && !stark_core::child_run_active(&chat_id) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        if state.runs.is_running(&chat_id) || stark_core::child_run_active(&chat_id) {
            return Err((
                StatusCode::CONFLICT,
                Json(json!({"error": "This chat is still stopping. Try again in a moment."})),
            ));
        }
    }
    let Some(removed_messages) = state
        .store
        .messages_from(&chat_id, &request.message_id)
        .await
        .map_err(|error| bad_request(error.to_string()))?
    else {
        return Err(not_found("Message not found"));
    };
    let user_message_ids: Vec<String> = removed_messages
        .iter()
        .filter(|message| message["role"] == "user")
        .filter_map(|message| message["id"].as_str().map(str::to_string))
        .collect();

    let mut report = stark_tools::RestoreReport::default();
    if request.restore_files != Some(false) && !user_message_ids.is_empty() {
        let root = state
            .store
            .chat_workspace_path(&chat_id)
            .await
            .ok()
            .flatten()
            .filter(|path| !path.is_empty())
            .unwrap_or(workspace);
        report = Checkpoint::restore_for_messages(
            std::path::Path::new(&root),
            &chat_id,
            &user_message_ids,
            request.force,
        );
        if !report.ok() && !request.force {
            return Err((
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "Some files changed after this checkpoint. Retry with force=true to overwrite them.",
                    "restore": report.to_json(),
                })),
            ));
        }
    }

    let Some((prompt, removed)) = state
        .store
        .truncate_from_message(&chat_id, &request.message_id)
        .await
        .map_err(|error| bad_request(error.to_string()))?
    else {
        return Err(not_found("Message not found"));
    };
    Ok(Json(json!({
        "ok": true,
        "prompt": prompt,
        "removed": removed,
        "restore": report.to_json(),
    })))
}

#[derive(Debug, Deserialize)]
struct ChatModeRequest {
    #[serde(default)]
    mode: String,
}

async fn chat_mode_handler(
    State(state): State<ServerState>,
    Path(chat_id): Path<String>,
    Json(request): Json<ChatModeRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let mode = request.mode.trim();
    if !matches!(mode, "plan" | "build") {
        return Err(bad_request("mode must be 'plan' or 'build'"));
    }
    let current = state
        .store
        .chat_mode(&chat_id)
        .await
        .map_err(|error| bad_request(error.to_string()))?;
    if current.is_none() {
        return Err(not_found("chat not found"));
    }
    if !state
        .store
        .set_chat_mode(&chat_id, mode)
        .await
        .map_err(|error| bad_request(error.to_string()))?
    {
        return Err(not_found("chat not found"));
    }
    Ok(Json(json!({"ok": true, "mode": mode})))
}

async fn chat_state_handler(
    State(state): State<ServerState>,
    Path(chat_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let mode = state
        .store
        .chat_mode(&chat_id)
        .await
        .map_err(|error| bad_request(error.to_string()))?;
    match mode {
        Some(mode) => Ok(Json(json!({"chat_id": chat_id, "mode": mode}))),
        None => Err(not_found("chat not found")),
    }
}

#[derive(Debug, Deserialize)]
struct SteerRequest {
    #[serde(default)]
    chat_id: String,
    #[serde(default)]
    message: String,
    /// OpenCode's inbox item id. The eventual user message takes this id.
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    delivery: Option<Delivery>,
}

/// Admit a prompt to the durable inbox, then hand it to a live run when one
/// exists. The row is written first; a crash leaves it for the inbox loop.
async fn admit_chat_input(
    state: &ServerState,
    chat_id: &str,
    id: Option<String>,
    delivery: Delivery,
    text: &str,
) -> Result<(String, bool), String> {
    // Upstream commits a staged revert before admitting new work
    // (session preparation), but only once the session is idle;
    // a steer into a running session defers it.
    let staged = !session_busy(state, chat_id)
        && state
            .store
            .get_revert(chat_id)
            .await
            .ok()
            .flatten()
            .is_some();
    if staged && let Err(error) = revert::commit_revert(state, chat_id).await {
        tracing::warn!("staged revert auto-commit failed for {chat_id}: {error}");
    }
    let id = id
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(next_input_id);
    let inserted = state
        .store
        .admit_input(
            chat_id,
            &id,
            "prompt",
            delivery.as_str(),
            text,
            &json!({}),
            None,
        )
        .await
        .map_err(|error| error.to_string())?;
    if inserted {
        // Upstream prompt hook: a user prompt resets the wake streak.
        watches::note_user_prompt(state, chat_id).await;
    }
    let live = if inserted {
        let input = RunInput {
            id: id.clone(),
            text: text.to_string(),
            images: Vec::new(),
        };
        let live = match delivery {
            Delivery::Steer => state.runs.steer(chat_id, input),
            Delivery::Queue => state.runs.follow_up(chat_id, input),
        };
        if live {
            state.runs.emit(
                chat_id,
                ServerEvent::new(
                    "inbox.enqueued",
                    json!({"chat_id": chat_id, "inbox_id": id, "delivery": delivery.as_str()}),
                ),
            );
        }
        live
    } else {
        state.runs.is_running(chat_id)
    };
    Ok((id, live))
}

async fn steer_handler(
    State(state): State<ServerState>,
    Json(request): Json<SteerRequest>,
) -> Json<Value> {
    let text = request.message.trim();
    if text.is_empty() || request.chat_id.trim().is_empty() {
        return Json(json!({"ok": false, "error": "chat_id and message are required"}));
    }
    let delivery = request.delivery.unwrap_or(Delivery::Steer);
    match admit_chat_input(&state, &request.chat_id, request.id, delivery, text).await {
        Ok((id, live)) => Json(json!({
            "ok": true,
            "inbox_id": id,
            "delivery": delivery.as_str(),
            "queued": !live,
        })),
        Err(error) => Json(json!({"ok": false, "error": error})),
    }
}

async fn follow_up_handler(
    State(state): State<ServerState>,
    Json(request): Json<SteerRequest>,
) -> Json<Value> {
    let text = request.message.trim();
    if text.is_empty() || request.chat_id.trim().is_empty() {
        return Json(json!({"ok": false, "error": "chat_id and message are required"}));
    }
    match admit_chat_input(&state, &request.chat_id, request.id, Delivery::Queue, text).await {
        Ok((id, live)) => Json(json!({
            "ok": true,
            "inbox_id": id,
            "delivery": "queue",
            "queued": !live,
        })),
        Err(error) => Json(json!({"ok": false, "error": error})),
    }
}

async fn cancel_inbox_handler(
    State(state): State<ServerState>,
    Path((chat_id, item)): Path<(String, String)>,
) -> Json<Value> {
    let ok = state.store.cancel_input(&item).await.unwrap_or(false);
    if ok {
        state.runs.emit(
            &chat_id,
            ServerEvent::new(
                "inbox.cancelled",
                json!({"chat_id": chat_id, "inbox_id": item}),
            ),
        );
    }
    Json(json!({"ok": ok, "chat_id": chat_id, "inbox_id": item}))
}

#[derive(Debug, Deserialize)]
struct InboxQuery {
    #[serde(default)]
    chat_id: String,
}

async fn inbox_payload(state: &ServerState, chat_id: &str) -> Value {
    let items = state.store.list_inputs(chat_id).await.unwrap_or_default();
    let steering = items.iter().filter(|item| item.delivery == "steer").count();
    let follow_up = items.iter().filter(|item| item.delivery == "queue").count();
    json!({
        "steering": steering,
        "follow_up": follow_up,
        "queued": items.len(),
        "items": items.iter().map(|item| item.to_json()).collect::<Vec<_>>(),
    })
}

async fn chat_inbox_handler(
    State(state): State<ServerState>,
    Path(chat_id): Path<String>,
) -> Json<Value> {
    Json(inbox_payload(&state, &chat_id).await)
}

async fn message_handler(
    State(state): State<ServerState>,
    Path((chat_id, message_id)): Path<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    match state.store.message(&chat_id, &message_id).await {
        Ok(Some(message)) => Ok(Json(message)),
        Ok(None) => Err(not_found("message not found")),
        Err(error) => Err(server_error(error.to_string())),
    }
}

async fn inbox_handler(
    State(state): State<ServerState>,
    Query(query): Query<InboxQuery>,
) -> Json<Value> {
    Json(inbox_payload(&state, &query.chat_id).await)
}

// ---------------------------------------------------------------------------
// PTY sessions (upstream `Pty` service). Transport divergence: cursor
// polling over HTTP instead of the WebSocket socket — attach/replay
// semantics are identical.
// DIVERGES FROM vendor/opencode (packages/server/src/handlers/pty-socket.ts):
// GET /output cursor polling replaces WS connect frames + tickets.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct PtySizeInput {
    #[serde(default)]
    cols: u16,
    #[serde(default)]
    rows: u16,
}

#[derive(Debug, Deserialize)]
struct PtyCreateRequest {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default)]
    cwd: Option<String>,
    /// Stark extension: resolve cwd from a registered workspace id.
    #[serde(default)]
    workspace_id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    env: Option<serde_json::Map<String, Value>>,
    #[serde(default)]
    size: Option<PtySizeInput>,
}

fn pty_error(error: stark_tools::pty::PtyError) -> (StatusCode, Json<Value>) {
    match error {
        stark_tools::pty::PtyError::NotFound(id) => {
            not_found(format!("PTY session not found: {id}"))
        }
        stark_tools::pty::PtyError::Exited(id) => not_found(format!("PTY session exited: {id}")),
        stark_tools::pty::PtyError::Failed(message) => bad_request(message),
    }
}

async fn pty_list_handler(State(state): State<ServerState>) -> Json<Value> {
    Json(json!(
        state
            .ptys
            .list()
            .iter()
            .map(|info| info.to_json())
            .collect::<Vec<_>>()
    ))
}

async fn pty_create_handler(
    State(state): State<ServerState>,
    Json(request): Json<PtyCreateRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let cwd = if let Some(cwd) = request.cwd.as_deref().filter(|v| !v.trim().is_empty()) {
        PathBuf::from(cwd.trim())
    } else if !request.workspace_id.trim().is_empty() {
        let path = workspace_path(&state, request.workspace_id.trim())
            .ok_or_else(|| not_found("workspace not found"))?;
        if path.is_empty() || !FsPath::new(&path).is_dir() {
            return Err(not_found("workspace folder not found"));
        }
        PathBuf::from(path)
    } else {
        state.harness_root.clone()
    };
    let env: Vec<(String, String)> = request
        .env
        .as_ref()
        .map(|map| {
            map.iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|value| (key.clone(), value.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    let info = state
        .ptys
        .create(stark_tools::pty::CreatePtyInput {
            command: request.command.clone(),
            args: request.args.clone(),
            cwd: Some(cwd),
            title: request.title.clone(),
            env,
            cols: request.size.as_ref().map(|size| size.cols),
            rows: request.size.as_ref().map(|size| size.rows),
        })
        .await
        .map_err(pty_error)?;
    Ok(Json(info.to_json()))
}

async fn pty_get_handler(
    State(state): State<ServerState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    Ok(Json(state.ptys.get(&id).map_err(pty_error)?.to_json()))
}

#[derive(Debug, Deserialize)]
struct PtyUpdateRequest {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    size: Option<PtySizeInput>,
}

async fn pty_update_handler(
    State(state): State<ServerState>,
    Path(id): Path<String>,
    Json(request): Json<PtyUpdateRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let size = request
        .size
        .as_ref()
        .map(|size| (size.cols.max(1), size.rows.max(1)));
    let info = state
        .ptys
        .update(&id, request.title.as_deref(), size)
        .map_err(pty_error)?;
    Ok(Json(info.to_json()))
}

async fn pty_remove_handler(
    State(state): State<ServerState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    state.ptys.remove(&id).map_err(pty_error)?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Debug, Deserialize)]
struct PtyWriteRequest {
    #[serde(default)]
    data: String,
}

async fn pty_write_handler(
    State(state): State<ServerState>,
    Path(id): Path<String>,
    Json(request): Json<PtyWriteRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    state
        .ptys
        .write(&id, &request.data)
        .await
        .map_err(pty_error)?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Debug, Deserialize)]
struct PtyOutputQuery {
    #[serde(default)]
    cursor: Option<i64>,
}

async fn pty_output_handler(
    State(state): State<ServerState>,
    Path(id): Path<String>,
    Query(query): Query<PtyOutputQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let out = state
        .ptys
        .output_since(&id, query.cursor)
        .map_err(pty_error)?;
    let mut body = json!({
        "output": out.replay,
        "cursor": out.cursor,
        "status": out.status,
    });
    if let Some(exit) = out.exit_code {
        body["exitCode"] = json!(exit);
    }
    Ok(Json(body))
}

/// `POST /api/pty/:ptyID/connect-token` (upstream
/// `pty.connectToken`): mint a single-use ticket. The custom header
/// forces a CORS preflight so browser pages cannot mint tickets
/// without passing origin policy.
async fn pty_connect_token_handler(
    State(state): State<ServerState>,
    Path(pty_id): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let header_ok = headers
        .get("x-opencode-ticket")
        .and_then(|value| value.to_str().ok())
        == Some("1");
    if !header_ok || !pty_origin_allowed(&headers) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "_tag": "ForbiddenError",
                "message": "Invalid PTY connect token request",
            })),
        )
            .into_response();
    }
    if state.ptys.get(&pty_id).is_err() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "_tag": "PtyNotFoundError",
                "ptyID": pty_id,
                "message": format!("PTY session not found: {pty_id}"),
            })),
        )
            .into_response();
    }
    let directory = aliases::query_directory(&state, &query);
    if !std::path::Path::new(&directory).is_dir() {
        return permissions::location_not_found(&directory);
    }
    let project = permissions::location_project(&state, &directory);
    let ticket = state
        .pty_tickets
        .issue_for(PTY_TICKET_KIND_EPHEMERAL, &pty_id);
    Json(json!({
        "location": {"directory": directory, "project": project},
        "data": {"ticket": ticket, "expires_in": PTY_TICKET_TTL.as_secs()},
    }))
    .into_response()
}

fn pty_replay_chunks(text: &str) -> Vec<String> {
    // Upstream chunks replay by UTF-16 code units (64Ki); char
    // chunks keep Rust strings valid at the same bound scale.
    const REPLAY_CHUNK: usize = 64 * 1024;
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut count = 0usize;
    for ch in text.chars() {
        current.push(ch);
        count += 1;
        if count >= REPLAY_CHUNK {
            chunks.push(std::mem::take(&mut current));
            count = 0;
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// `GET /api/pty/:ptyID/connect` (upstream `pty.connect`): websocket
/// streaming PTY output and accepting terminal input. Outbound
/// frames are raw text chunks plus one binary meta frame carrying
/// the absolute cursor after replay.
async fn pty_connect_handler(
    State(state): State<ServerState>,
    Path(pty_id): Path<String>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
    headers: HeaderMap,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> Response {
    if !pty_origin_allowed(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Some(ticket) = single_search_param(raw_query.as_deref(), "ticket")
        && !state
            .pty_tickets
            .consume_for(PTY_TICKET_KIND_EPHEMERAL, &ticket, &pty_id)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    // Upstream 404s a missing PTY before the upgrade (an exited but
    // retained session still upgrades, then 4404s at attach).
    if state.ptys.get(&pty_id).is_err() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let cursor: Option<i64> =
        single_search_param(raw_query.as_deref(), "cursor").and_then(|raw| parse_pty_cursor(&raw));
    let manager = state.ptys.clone();
    ws.on_upgrade(move |socket| async move {
        use axum::extract::ws::{CloseFrame, Message};
        use futures_util::{SinkExt, StreamExt};

        let (mut sender, mut receiver) = socket.split();
        let (attach, mut rx) = match manager.attach(&pty_id, cursor) {
            Ok(pair) => pair,
            Err(stark_tools::pty::PtyError::NotFound(_)) => {
                let _ = sender
                    .send(Message::Close(Some(CloseFrame {
                        code: 4404,
                        reason: "session not found".into(),
                    })))
                    .await;
                return;
            }
            Err(stark_tools::pty::PtyError::Exited(_)) => {
                let _ = sender
                    .send(Message::Close(Some(CloseFrame {
                        code: 4404,
                        reason: "session exited".into(),
                    })))
                    .await;
                return;
            }
            Err(_) => {
                let _ = sender
                    .send(Message::Close(Some(CloseFrame {
                        code: 1011,
                        reason: "pty attach failed".into(),
                    })))
                    .await;
                return;
            }
        };
        let token = attach.token.clone();
        for chunk in pty_replay_chunks(&attach.replay) {
            if sender.send(Message::Text(chunk.into())).await.is_err() {
                manager.detach(&pty_id, &token);
                return;
            }
        }
        let mut meta = vec![0u8];
        meta.extend_from_slice(json!({"cursor": attach.cursor}).to_string().as_bytes());
        if sender.send(Message::Binary(meta.into())).await.is_err() {
            manager.detach(&pty_id, &token);
            return;
        }
        loop {
            tokio::select! {
                incoming = receiver.next() => {
                    match incoming {
                        Some(Ok(Message::Text(text))) => {
                            let _ = manager.write(&pty_id, &text).await;
                        }
                        Some(Ok(Message::Binary(bytes))) => {
                            if let Ok(text) = std::str::from_utf8(&bytes) {
                                let _ = manager.write(&pty_id, text).await;
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            let _ = sender.send(Message::Pong(payload)).await;
                        }
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Err(_)) => break,
                        _ => {}
                    }
                }
                chunk = rx.recv() => {
                    match chunk {
                        Some(text) => {
                            if sender.send(Message::Text(text.into())).await.is_err() {
                                break;
                            }
                        }
                        // Subscriber channel closed: the process
                        // exited or the session was removed while
                        // attached (upstream `onEnd` -> Close(1000)).
                        None => {
                            let _ = sender
                                .send(Message::Close(Some(CloseFrame {
                                    code: 1000,
                                    reason: "".into(),
                                })))
                                .await;
                            break;
                        }
                    }
                }
            }
        }
        manager.detach(&pty_id, &token);
    })
    .into_response()
}

/// First-value query param (upstream `URLSearchParams.get`
/// semantics) with trimming, for tunnel identity fallbacks.
fn tunnel_query_param(raw_query: Option<&str>, key: &str) -> Option<String> {
    let query = raw_query?;
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.trim().to_string())
}

fn decode_uri_component(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// JS `Number()` for the protocol header/query: decimal, hex,
/// empty (0), and Infinity spellings.
fn tunnel_js_number(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(0.0);
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        return i64::from_str_radix(hex, 16).ok().map(|v| v as f64);
    }
    trimmed.parse::<f64>().ok()
}

/// `GET /api/experimental/browser/tunnel` (upstream
/// `browser.tunnel`): binary WebSocket multiplexing one live
/// desktop browser attachment, authorized by a single-use
/// attachment-bound ticket header. Checks run in upstream order;
/// a consumed ticket hands the socket to the binding's upgrade
/// callback (the attachment owner registers bindings via
/// `browser_tunnel::gateway().issue_ticket`).
async fn browser_tunnel_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
    headers: HeaderMap,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> Response {
    if !pty_origin_allowed(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let query_ticket = raw_query.as_deref().is_some_and(|query| {
        url::form_urlencoded::parse(query.as_bytes()).any(|(key, _)| key == "ticket")
    });
    if query_ticket {
        return StatusCode::FORBIDDEN.into_response();
    }
    // Upstream reads `header?.trim() ?? query`: a present-but-blank
    // header yields "" (no query fallback, fails the gates below);
    // only an absent header falls back to the query string.
    let header = |name: &str| -> Option<String> {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.trim().to_string())
    };
    let query_header = |name: &str, query_key: &str| -> Option<String> {
        match header(name) {
            Some(value) => Some(value),
            None => tunnel_query_param(raw_query.as_deref(), query_key),
        }
    };
    if header("x-opencode-browser-ticket").is_none() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let ticket = header("x-opencode-browser-ticket").unwrap_or_default();
    // NOTE: upstream additionally decodes Session.ID (must start
    // with "ses"); Stark session ids have no such prefix, so any
    // non-empty id reaches consume (binding mismatch still 403s
    // fail-closed without burning the ticket).
    let session_id =
        query_header("x-opencode-browser-session", "sessionID").filter(|value| !value.is_empty());
    let connection_id = query_header("x-opencode-browser-connection", "connectionID")
        .filter(|value| !value.is_empty());
    let protocol_raw = query_header("x-opencode-browser-protocol", "protocol");
    let protocol_ok = protocol_raw
        .and_then(|raw| tunnel_js_number(&raw))
        .is_some_and(|value| value == 1.0);
    let (Some(session_id), Some(connection_id)) = (session_id, connection_id) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    if !protocol_ok {
        return StatusCode::FORBIDDEN.into_response();
    }
    // Upstream requestRef: `location[directory]` query, else the
    // percent-decoded `x-opencode-directory` header, else cwd.
    // Stark's `?directory=` dialect remains as the last fallback.
    let directory = tunnel_query_param(raw_query.as_deref(), "location[directory]")
        .filter(|value| !value.is_empty())
        .or_else(|| {
            header("x-opencode-directory")
                .filter(|value| !value.is_empty())
                .map(|value| decode_uri_component(&value))
        })
        .unwrap_or_else(|| aliases::query_directory(&state, &query));
    let Some(binding) = browser_tunnel::gateway().consume_ticket(browser_tunnel::ConsumeInput {
        ticket,
        directory: directory.clone(),
        session_id,
        connection_id,
        protocol: browser_tunnel::BROWSER_TUNNEL_PROTOCOL_VERSION,
    }) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    // Upstream resolves the location services only after a ticket
    // binds; an unknown directory still fails tagged 404 here (the
    // ticket is already consumed, as upstream).
    let mut validation_query = query.clone();
    validation_query.insert("directory".to_string(), directory);
    if let Err(response) = permissions::plugin_location(&state, &validation_query) {
        return *response;
    }
    ws.max_message_size(browser_tunnel::MAX_WS_FRAME_BYTES)
        .max_frame_size(browser_tunnel::MAX_WS_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            (binding.on_upgrade)(socket).await;
        })
}

// ---------------------------------------------------------------------------
// Shell commands (upstream `Shell` service handlers).
// ---------------------------------------------------------------------------

fn shell_error(error: stark_tools::shell::ShellError) -> (StatusCode, Json<Value>) {
    match error {
        stark_tools::shell::ShellError::NotFound(id) => {
            not_found(format!("Shell command not found: {id}"))
        }
        other => bad_request(other.to_string()),
    }
}

async fn shell_list_handler(State(state): State<ServerState>) -> Json<Value> {
    match state.shells.list().await {
        Ok(infos) => Json(json!(
            infos
                .iter()
                .map(|info| info.to_info_json())
                .collect::<Vec<_>>()
        )),
        Err(_) => Json(json!([])),
    }
}

#[derive(Debug, Deserialize)]
struct ShellCreateRequest {
    command: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    timeout: Option<i64>,
    #[serde(default)]
    metadata: Option<Value>,
}

async fn shell_create_handler(
    State(state): State<ServerState>,
    Json(request): Json<ShellCreateRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let cwd = request
        .cwd
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state.harness_root.clone());
    let metadata = request.metadata.clone().unwrap_or_else(|| json!({}));
    let session_id = metadata
        .get("sessionID")
        .and_then(Value::as_str)
        .map(str::to_string);
    let record = state
        .shells
        .create(stark_tools::shell::CreateShellInput {
            command: request.command.clone(),
            cwd,
            timeout_ms: request.timeout.unwrap_or(0).max(0),
            shell_program: None,
            compat: false,
            env_extra: Vec::new(),
            metadata,
            tool_call: None,
            session_id,
            call_id: None,
            retain: false,
        })
        .await
        .map_err(shell_error)?;
    Ok(Json(record.to_info_json()))
}

async fn shell_get_handler(
    State(state): State<ServerState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    Ok(Json(
        state
            .shells
            .get(&id)
            .await
            .map_err(shell_error)?
            .to_info_json(),
    ))
}

#[derive(Debug, Deserialize)]
struct ShellOutputQuery {
    #[serde(default)]
    cursor: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
}

async fn shell_output_handler(
    State(state): State<ServerState>,
    Path(id): Path<String>,
    Query(query): Query<ShellOutputQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let out = state
        .shells
        .output(&id, query.cursor.unwrap_or(0), query.limit.unwrap_or(65536))
        .await
        .map_err(shell_error)?;
    Ok(Json(out.to_json()))
}

async fn shell_remove_handler(
    State(state): State<ServerState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    state.shells.remove(&id).await.map_err(shell_error)?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Debug, Deserialize)]
struct BrowserPreviewRequest {
    #[serde(default)]
    url: String,
}

async fn browser_preview_handler(
    State(state): State<ServerState>,
    Json(request): Json<BrowserPreviewRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let preview = stark_tools::browser_preview(&state.harness_root, &request.url)
        .await
        .map_err(bad_request)?;
    Ok(Json(preview))
}

#[derive(Debug, Deserialize)]
struct SnapshotQuery {
    #[serde(default)]
    workspace_path: String,
    limit: Option<usize>,
    #[serde(default)]
    force: bool,
}

async fn snapshot_workspace(state: &ServerState, chat_id: &str, requested: &str) -> Option<String> {
    if !requested.trim().is_empty() {
        return Some(requested.trim().to_string());
    }
    state
        .store
        .chat_workspace_path(chat_id)
        .await
        .ok()
        .flatten()
        .filter(|path| !path.is_empty())
}

async fn snapshots_handler(
    State(state): State<ServerState>,
    Path(chat_id): Path<String>,
    Query(query): Query<SnapshotQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let workspace = snapshot_workspace(&state, &chat_id, &query.workspace_path).await;
    let Some(workspace) = workspace else {
        return Ok(Json(json!({"groups": [], "workspace_path": ""})));
    };
    let limit = query.limit.unwrap_or(100);
    let groups = Checkpoint::list(std::path::Path::new(&workspace), &chat_id, limit);
    Ok(Json(json!({
        "groups": groups,
        "workspace_path": workspace,
        "chat_id": chat_id,
    })))
}

async fn restore_snapshot_handler(
    State(state): State<ServerState>,
    Path((chat_id, snap_id)): Path<(String, String)>,
    Query(query): Query<SnapshotQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let Some(workspace) = snapshot_workspace(&state, &chat_id, &query.workspace_path).await else {
        return Err(bad_request("no workspace_path"));
    };
    if !query.force
        && let Some((path, true)) =
            Checkpoint::inspect_snapshot(std::path::Path::new(&workspace), &chat_id, &snap_id)
    {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({
                "ok": false,
                "message": format!("{path} has changed since this snapshot; retry with force=true"),
            })),
        ));
    }
    let (ok, message) =
        Checkpoint::restore_snapshot(std::path::Path::new(&workspace), &chat_id, &snap_id);
    if !ok {
        return Err(not_found(message));
    }
    Ok(Json(json!({"ok": true, "message": message})))
}

async fn restore_run_handler(
    State(state): State<ServerState>,
    Path((chat_id, run_id)): Path<(String, String)>,
    Query(query): Query<SnapshotQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let Some(workspace) = snapshot_workspace(&state, &chat_id, &query.workspace_path).await else {
        return Err(bad_request("no workspace_path"));
    };
    let (ok, messages) =
        Checkpoint::restore_run(std::path::Path::new(&workspace), &chat_id, &run_id);
    Ok(Json(json!({"ok": ok, "messages": messages})))
}

/// Browser origins that may call the local API. Rune web and loopback dev
/// servers are explicit; any other website is rejected before CORS can
/// advertise the response. Loopback-only local processes are still trusted by
/// the auth middleware.
fn allowed_origins() -> &'static Vec<String> {
    static ORIGINS: OnceLock<Vec<String>> = OnceLock::new();
    ORIGINS.get_or_init(|| {
        std::env::var("STARK_ALLOWED_ORIGINS")
            .ok()
            .map(|value| value.split(',').filter_map(normalize_origin).collect())
            .unwrap_or_default()
    })
}

fn normalize_origin(value: &str) -> Option<String> {
    let value = value.trim().trim_end_matches('/');
    if value.is_empty() || value.eq_ignore_ascii_case("null") {
        return None;
    }
    Some(value.to_ascii_lowercase())
}

fn is_loopback_origin(origin: &str) -> bool {
    let Some(rest) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split_once(']').map(|(host, _)| host).unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

fn host_only(value: &str) -> String {
    let value = value.trim().to_ascii_lowercase();
    if value.starts_with('[') {
        return value
            .split_once(']')
            .map(|(host, _)| host.trim_start_matches('[').to_string())
            .unwrap_or(value);
    }
    match value.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|character| character.is_ascii_digit()) => {
            host.to_string()
        }
        _ => value,
    }
}

fn allowed_hosts() -> &'static Vec<String> {
    static HOSTS: OnceLock<Vec<String>> = OnceLock::new();
    HOSTS.get_or_init(|| {
        std::env::var("STARK_ALLOWED_HOSTS")
            .ok()
            .map(|value| {
                value
                    .split(',')
                    .map(host_only)
                    .filter(|host| !host.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    })
}

fn loopback_bind() -> bool {
    static LOOPBACK: OnceLock<bool> = OnceLock::new();
    *LOOPBACK.get_or_init(|| {
        let host = std::env::var("STARK_HOST")
            .or_else(|_| std::env::var("STARK_BIND"))
            .unwrap_or_else(|_| "127.0.0.1".to_string());
        let host = host.trim();
        host.eq_ignore_ascii_case("127.0.0.1")
            || host.eq_ignore_ascii_case("localhost")
            || host == "::1"
            || host == "[::1]"
    })
}

/// Optional browser shell directory. `STARK_WEB_DIR` wins; otherwise the
/// release layout puts `web/` beside the server binary, so a server rollback
/// also rolls back its matching shell.
fn static_web_dir() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("STARK_WEB_DIR") {
        let path = PathBuf::from(raw.trim());
        if path.is_dir() {
            return Some(path);
        }
        tracing::warn!(
            "STARK_WEB_DIR is not a directory: {}; web shell disabled",
            path.display()
        );
    }
    let exe = std::env::current_exe().ok()?;
    let path = exe.parent()?.join("web");
    if path.is_dir() {
        return Some(path);
    }
    #[cfg(debug_assertions)]
    {
        let dev = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../desktop-rune/web");
        if dev.join("pkg").is_dir() {
            return Some(dev);
        }
    }
    None
}

fn host_allowed(host_header: &str) -> bool {
    let host = host_only(host_header);
    if host.is_empty() {
        return false;
    }
    if matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return true;
    }
    allowed_hosts().iter().any(|allowed| allowed == &host)
}

fn origin_allowed(origin: &str, headers: &HeaderMap) -> bool {
    let Some(origin) = normalize_origin(origin) else {
        return false;
    };
    if allowed_origins()
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&origin))
        || is_loopback_origin(&origin)
    {
        return true;
    }
    // Same-origin requests (Rune web, custom port) are allowed when the
    // Origin authority matches the Host header.
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let host = host.trim().to_ascii_lowercase();
    origin == format!("http://{host}") || origin == format!("https://{host}")
}

/// Rejects browser requests from unknown origins and, when the server is
/// bound to loopback, requests whose Host is not a local name. This closes the
/// DNS-rebinding / malicious-webpage path to the API without breaking Rune
/// web or a loopback dev server.
async fn origin_guard(
    request: axum::extract::Request,
    next: middleware::Next,
) -> axum::response::Response {
    let headers = request.headers();
    if let Some(origin) = headers.get(ORIGIN).and_then(|value| value.to_str().ok())
        && !origin_allowed(origin, headers)
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "Origin is not allowed to call the local API"})),
        )
            .into_response();
    }
    if loopback_bind()
        && let Some(host) = headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
        && !host_allowed(host)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Host is not a loopback name"})),
        )
            .into_response();
    }
    next.run(request).await
}

async fn auth_middleware(
    State(state): State<ServerState>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> axum::response::Response {
    // Only API calls require the pairing token. The server no longer serves
    // a browser shell; Rune connects directly to the API.
    let path = request.uri().path();
    if !path.starts_with("/api/") {
        return next.run(request).await;
    }
    let local = address.ip().is_loopback();
    if local || request.method() == axum::http::Method::OPTIONS {
        return next.run(request).await;
    }
    // Machine file reads authorize by exact-path ticket in the query
    // (validated by the handler); media elements cannot set headers.
    if machines::is_ticket_file_read(path, request.uri().query()) {
        return next.run(request).await;
    }
    // The machine link takes no server password (upstream): its Noise
    // handshake is the only way in, and anything else closes silently.
    if stark_config::flags::enabled("machines")
        && machines::is_link_upgrade(path, request.headers(), request.method())
    {
        return next.run(request).await;
    }
    // Client MCP sockets authorize by single-use ticket in the query
    // (validated by the handler before upgrade).
    if path == "/api/experimental/client-mcp"
        && request
            .uri()
            .query()
            .is_some_and(|q| q.split('&').any(|pair| pair.starts_with("ticket=")))
    {
        return next.run(request).await;
    }
    // PTY connect sockets (ephemeral + persistent) authorize by
    // single-use ticket in the query (upstream authorization layer
    // bypasses credentials the same way; handler consumes it).
    if request.method() == axum::http::Method::GET
        && is_pty_connect_path(path)
        && single_search_param(request.uri().query(), "ticket").is_some()
    {
        return next.run(request).await;
    }
    // Browser tunnel upgrades authorize by attachment ticket header
    // (upstream bypass); the handler validates it.
    if request.method() == axum::http::Method::GET
        && path == "/api/experimental/browser/tunnel"
        && request
            .headers()
            .get("x-opencode-browser-ticket")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| !value.trim().is_empty())
        && request
            .headers()
            .get("upgrade")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
    {
        return next.run(request).await;
    }
    let token = request
        .headers()
        .get("x-api-token")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    // Browsers cannot set a header on a WebSocket handshake. The voice socket
    // accepts the same pairing token as a query parameter; native clients
    // keep using the header.
    let token = if token.is_empty() && path == "/api/voice/ws" {
        request
            .uri()
            .query()
            .map(websocket_query_token)
            .unwrap_or("")
    } else {
        token
    };
    if state.pairing.authorize(token) {
        return next.run(request).await;
    }
    // Bad tokens are cheap to guess and this endpoint is reachable from the
    // LAN. A small fixed delay caps brute-force attempts without affecting
    // legitimate clients (which send the right token on the first try).
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": "Pairing required"})),
    )
        .into_response()
}

/// The pairing token a browser attaches to the voice WebSocket URL. Only that
/// one handshake uses a query parameter; every other API call uses a header.
fn websocket_query_token(query: &str) -> &str {
    query
        .split('&')
        .find_map(|pair| {
            let (name, value) = pair.split_once('=')?;
            (name == "token" && !value.is_empty()).then_some(value)
        })
        .unwrap_or("")
}

async fn pairing_handler(
    State(state): State<ServerState>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !address.ip().is_loopback() {
        return Err((StatusCode::FORBIDDEN, Json(json!({"error": "Local only"}))));
    }
    Ok(Json(json!({"token": state.pairing.token()})))
}

#[derive(Debug, Deserialize)]
struct IssuePairingRequest {
    #[serde(default)]
    name: String,
}

async fn pairing_devices_handler(
    State(state): State<ServerState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    Ok(Json(json!({ "devices": state.pairing.devices() })))
}

async fn pairing_issue_handler(
    State(state): State<ServerState>,
    Json(request): Json<IssuePairingRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let issued = state.pairing.issue(&request.name);
    Ok(Json(json!({
        "id": issued.device.id,
        "name": issued.device.name,
        "token": issued.token,
        "created_at": issued.device.created_at,
    })))
}

async fn pairing_revoke_handler(
    State(state): State<ServerState>,
    Path(device_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let removed = state.pairing.revoke(&device_id);
    Ok(Json(json!({ "ok": removed, "id": device_id })))
}

async fn pairing_rotate_handler(
    State(state): State<ServerState>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !address.ip().is_loopback() {
        return Err((StatusCode::FORBIDDEN, Json(json!({"error": "Local only"}))));
    }
    Ok(Json(json!({"token": state.pairing.rotate()})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::durable_agents::spawn_agent_run;
    use crate::group_runner::{
        group_item_runtime, run_group_chat, run_group_item, run_group_planner, run_group_supervisor,
    };
    use stark_orchestration::{CommandLedger, MemoryCommandLedger};
    use stark_store::NewGroupMessage;

    #[test]
    fn parses_opencode_usage_meters() {
        let value = json!({
            "usage": {
                "rolling": {"status": "ok", "percent": 42, "resetsAt": "2099-01-01T00:00:00Z"},
                "weekly": {"status": "ok", "percent": 12.5, "resetsAt": "2099-01-02T00:00:00Z"},
                "monthly": {"status": "rate-limited", "percent": 100, "resetsAt": "2099-01-03T00:00:00Z"}
            }
        });
        let usage = parse_opencode_usage(&value);
        assert_eq!(usage["rolling"]["percent"], 42.0);
        assert_eq!(usage["weekly"]["percent"], 12.5);
        assert_eq!(usage["monthly"]["status"], "rate-limited");
        assert!(parse_opencode_usage(&json!({})).is_null());
        assert!(parse_opencode_usage(&json!({"usage": {}})).is_null());
    }

    #[test]
    fn usage_passthrough_keeps_dashboard_fields_when_present() {
        let value = json!({
            "usage": {
                "rolling": {"status": "ok", "percent": 1, "resetsAt": "2099-01-01T00:00:00Z"},
                "weekly": {"status": "ok", "percent": 2, "resetsAt": "2099-01-02T00:00:00Z"},
                "monthly": {"status": "ok", "percent": 3, "resetsAt": "2099-01-03T00:00:00Z"},
                "tokens": 6930000000u64,
                "requests": 19893u64,
                "by_model": [{"model": "deepseek-v4.1-flash", "tokens": 100}]
            }
        });
        let usage = parse_opencode_usage(&value);
        assert_eq!(usage["rolling"]["percent"], 1.0);
        assert_eq!(usage["tokens"], 6930000000u64);
        assert_eq!(usage["requests"], 19893u64);
        assert_eq!(usage["by_model"][0]["model"], "deepseek-v4.1-flash");
    }

    async fn group_provider_response(
        axum::extract::State(fails): axum::extract::State<bool>,
        Json(_body): Json<Value>,
    ) -> axum::response::Response {
        use axum::body::Body;
        use axum::http::header;
        use axum::response::Response;

        if fails {
            return Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(Body::from("mock provider failure"))
                .unwrap();
        }
        let request = _body.to_string();
        let content = if request.contains("planning lead") {
            r#"```json
{"summary":"Mock plan","milestones":[{"title":"Build","detail":"Deliver the result","items":[{"title":"Write it","detail":"Create the deliverable","acceptance":[],"owner":null,"requires_approval":false}]}]}
```"#
        } else {
            "Group item complete"
        };
        let frame = json!({"choices":[{"delta":{"content":content}}]}).to_string();
        let stop = json!({"choices":[{"delta":{},"finish_reason":"stop"}]}).to_string();
        let body = format!("data: {frame}\n\ndata: {stop}\n\ndata: [DONE]\n\n");
        Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from(body))
            .unwrap()
    }

    async fn group_provider(fails: bool) -> String {
        use axum::Router;
        use axum::routing::post;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/chat/completions", post(group_provider_response))
            .with_state(fails);
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{address}")
    }

    fn write_mock_provider_config(root: &std::path::Path, base_url: &str) {
        let dir = root.join(".deep_agents").join("config");
        std::fs::create_dir_all(&dir).unwrap();
        let config = json!({
            "version": 1,
            "active": "opencode",
            "providers": {
                "opencode": {
                    "label": "Mock",
                    "base_url": base_url,
                    "key_env": "STARK_TEST_MOCK_KEY",
                    "default_model": "mock",
                    "models": {
                        "mock": {"id": "mock", "label": "Mock", "reasoning": false}
                    }
                }
            },
            "matrix": {
                "opencode": {
                    "orchestrator": {"model": "mock", "thinking": "none"},
                    "workspace": {"model": "mock", "thinking": "none"},
                    "specialist": {"model": "mock", "thinking": "none"}
                }
            }
        });
        std::fs::write(
            dir.join("providers.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
    }

    async fn group_test_state(root: &std::path::Path, base_url: String) -> ServerState {
        write_mock_provider_config(root, &base_url);
        let store = ChatStore::open(root).await.unwrap();
        let provider = Provider::new(ProviderConfig {
            mode: "deepseek".to_string(),
            base_url,
            api_key: "test".to_string(),
            model: "mock".to_string(),
        })
        .unwrap();
        let config = Arc::new(ConfigStore::open(root));
        let mut provider_map = HashMap::new();
        provider_map.insert("opencode".to_string(), provider.clone());
        let spaces = space_store::SpaceStore::new(store.clone()).await;
        let (permissions, _permission_rx) =
            permissions::build_permission_service(store.clone(), root);
        let (forms, _forms_rx) = permissions::build_form_service();
        ServerState {
            permissions,
            forms,
            event_feed: event_feed::EventFeed::new(spaces.clone()),
            spaces,
            store,
            provider,
            config,
            providers: Arc::new(provider_map),
            provider_health: Arc::new(Mutex::new(HashMap::new())),
            questions: Arc::new(QuestionBroker::new()),
            runs: Arc::new(RunManager::default()),
            ptys: Arc::new(stark_tools::pty::PtyManager::new()),
            shells: stark_tools::shell::ShellManager::for_harness(root).await,
            persistent_ptys: persistent_pty_service(root),
            pty_tickets: Arc::default(),
            registry_cache: Arc::new(Mutex::new(None)),
            registry: WorkspaceRegistry::new(root),
            groups: GroupStore::new(root.join("projects")),
            pairing: Arc::new(PairingStore::new(root)),
            ui_state_path: root.join(".deep_agents").join("ui_state.json"),
            harness_root: root.to_path_buf(),
            voice: None,
        }
    }

    #[tokio::test]
    async fn stop_tree_cancels_jobs_and_reaches_deep_children() {
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let workspace = dir.path().to_string_lossy().to_string();
        let root_chat = state
            .store
            .create_chat("ws-harness", &workspace, "Root", "mock")
            .await
            .unwrap();
        let root_id = root_chat["id"].as_str().unwrap().to_string();
        // A 12-deep child chain: beyond the old silent depth cap of 8.
        let mut parent_id = root_id.clone();
        let mut deepest_id = root_id.clone();
        for _ in 0..12 {
            let child = state
                .store
                .create_child_chat("ws-harness", &workspace, "lvl", "mock", &parent_id)
                .await
                .unwrap();
            deepest_id = child["id"].as_str().unwrap().to_string();
            parent_id = deepest_id.clone();
        }
        state
            .store
            .admit_input(
                &deepest_id,
                "in-deep",
                "prompt",
                "queue",
                "hello",
                &json!({}),
                None,
            )
            .await
            .unwrap();
        // A running codemode job owned by the root session.
        let registry = stark_tools::job_registry::JobRegistry::for_root(dir.path().to_path_buf());
        registry.register(stark_tools::job_registry::JobInfo::new(
            "cm_stop_test",
            stark_tools::job_registry::JobKind::Codemode,
            root_id.clone(),
        ));
        let stopped = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            stop_tree(&state, &root_id),
        )
        .await
        .expect("stop_tree must settle, not hang");
        assert!(stopped, "job cancel + deep inbox cancel must register");
        let info = registry.get("cm_stop_test").expect("job retained");
        assert_eq!(info.status, stark_tools::job_registry::JobStatus::Cancelled);
        assert_eq!(
            state.store.list_inputs(&deepest_id).await.unwrap().len(),
            0,
            "deepest pending inbox must be cancelled"
        );
    }

    async fn group_with_items(dir: &std::path::Path, items: Value) -> GroupStore {
        let groups = GroupStore::new(dir.join("projects"));
        groups
            .create(
                &json!({
                    "id": "mock-run",
                    "goal": "Do things",
                    "milestones": [{
                        "id": "m1",
                        "title": "Build",
                        "items": items,
                    }]
                }),
                "ws-harness",
            )
            .await
            .unwrap();
        groups
    }

    async fn group_with_one_ready_item(root: &std::path::Path) -> GroupStore {
        let groups = GroupStore::new(root.join("projects"));
        let work = root.join("real-work");
        std::fs::create_dir_all(&work).unwrap();
        groups.create(&json!({
            "id": "mock-run",
            "goal": "Create a small deliverable",
            "workspace_path": work.to_string_lossy(),
            "members": [{"agent_key": "developer", "amount": 1}],
            "milestones": [{
                "id": "m1",
                "title": "Build",
                "items": [{"id": "i1", "title": "Write it", "detail": "Create the deliverable", "max_attempts": 1, "acceptance": ["It exists"]}]
            }]
        }), "ws-harness").await.unwrap();
        groups
    }

    async fn group_with_chat_project(root: &std::path::Path) -> GroupStore {
        let groups = GroupStore::new(root.join("projects"));
        let work = root.join("chat-work");
        std::fs::create_dir_all(&work).unwrap();
        groups
            .create(
                &json!({
                    "id": "chat-run",
                    "title": "Chat project",
                    "goal": "Talk to the team",
                    "workspace_path": work.to_string_lossy(),
                    "members": [{"agent_key": "developer", "amount": 2}],
                    "milestones": [{"id": "m1", "title": "Build"}],
                    "standup_minutes": 30
                }),
                "ws-harness",
            )
            .await
            .unwrap();
        groups
    }

    #[tokio::test]
    async fn group_chat_turn_replies_to_the_owner() {
        let dir = tempfile::tempdir().unwrap();
        let groups = group_with_chat_project(dir.path()).await;
        let detail = groups.detail("chat-run", 0).await.unwrap();
        let member_id = detail["members"][0]["id"].as_str().unwrap().to_string();
        let display = detail["members"][0]["display"]
            .as_str()
            .unwrap()
            .to_string();
        let to = vec![display.clone()];
        groups
            .send_addressed(NewGroupMessage {
                project_id: "chat-run",
                body: "How is the migration going?",
                to: &to,
                kind: "note",
                intent: "ask",
                from_kind: "owner",
                from_member_id: None,
                from_label: "owner",
                item_id: None,
                run_id: None,
                reply_to: None,
                reply_all: false,
                deliver: true,
            })
            .await
            .unwrap();
        let candidates = groups.members_with_unread("chat-run").await.unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0]["member_id"], member_id);
        let trigger = candidates[0]["last_seq"].as_i64().unwrap();
        let run = groups
            .claim_chat_run("chat-run", &member_id, "developer", "", trigger, &json!({}))
            .await
            .unwrap()
            .expect("chat run claimed");
        let state = group_test_state(dir.path(), group_provider(false).await).await;
        run_group_chat(
            state,
            groups.clone(),
            "chat-run".to_string(),
            member_id.clone(),
            run,
            trigger,
            0,
        )
        .await;
        let detail = groups.detail("chat-run", 50).await.unwrap();
        let messages = detail["messages"].as_array().unwrap();
        assert!(
            messages.iter().any(|message| {
                message["from"] == display
                    && message["to"] == "owner"
                    && message["kind"] == "reply"
                    && message["body"]
                        .as_str()
                        .unwrap_or("")
                        .contains("Group item complete")
            }),
            "reply missing: {messages:?}"
        );
        assert!(
            groups
                .unread_for_member("chat-run", &member_id, 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            detail["runs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|run| run["kind"] == "chat" && run["status"] == "complete")
        );
    }

    #[tokio::test]
    async fn group_supervisor_chat_replies_and_standup_schedules_next() {
        let dir = tempfile::tempdir().unwrap();
        let groups = group_with_chat_project(dir.path()).await;
        let to = vec!["orchestrator".to_string()];
        groups
            .send_addressed(NewGroupMessage {
                project_id: "chat-run",
                body: "What should the team do next?",
                to: &to,
                kind: "note",
                intent: "ask",
                from_kind: "owner",
                from_member_id: None,
                from_label: "owner",
                item_id: None,
                run_id: None,
                reply_to: None,
                reply_all: false,
                deliver: true,
            })
            .await
            .unwrap();
        let state = group_test_state(dir.path(), group_provider(false).await).await;
        let trigger = groups
            .unread_for_supervisor("chat-run", 10)
            .await
            .unwrap()
            .last()
            .and_then(|message| message["seq"].as_i64())
            .unwrap();
        let run = groups
            .claim_supervisor_run(
                "chat-run",
                "orchestrator",
                "",
                "supervisor",
                Some(trigger),
                &json!({}),
            )
            .await
            .unwrap()
            .expect("supervisor run claimed");
        run_group_supervisor(
            state.clone(),
            groups.clone(),
            "chat-run".to_string(),
            run,
            "supervisor",
            trigger,
        )
        .await;
        let detail = groups.detail("chat-run", 50).await.unwrap();
        assert!(
            detail["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| { message["from"] == "Orchestrator" && message["to"] == "owner" })
        );

        let standup = groups
            .claim_supervisor_run("chat-run", "orchestrator", "", "standup", None, &json!({}))
            .await
            .unwrap()
            .expect("standup claimed");
        run_group_supervisor(
            state,
            groups.clone(),
            "chat-run".to_string(),
            standup,
            "standup",
            0,
        )
        .await;
        let detail = groups.detail("chat-run", 0).await.unwrap();
        assert!(detail["project"]["next_standup_at"].as_f64().is_some());
        assert!(
            detail["runs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|run| { run["kind"] == "standup" && run["status"] == "complete" })
        );
    }

    #[tokio::test]
    async fn ask_pending_route_exposes_chat_id_for_voice_routing() {
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), group_provider(false).await).await;
        let broker = state.questions.clone();
        let ask = tokio::spawn(async move {
            broker
                .ask(
                    "voice-chat-1",
                    vec![serde_json::json!({"id": "q1", "question": "Go?"})],
                    30,
                )
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let Json(body) = pending_handler(State(state.clone())).await;
        let batches = body["batches"].as_array().cloned().unwrap_or_default();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0]["chat_id"], serde_json::json!("voice-chat-1"));
        let batch_id = batches[0]["batch_id"].as_str().unwrap().to_string();
        assert!(state.questions.answer(
            &batch_id,
            vec![serde_json::json!({"id": "q1", "custom": "yes"})]
        ));
        let answers = ask.await.unwrap().expect("ask resolves");
        assert_eq!(answers[0]["custom"], serde_json::json!("yes"));
    }

    #[tokio::test]
    async fn group_item_with_needs_approval_tag_parks_without_running() {
        let dir = tempfile::tempdir().unwrap();
        let groups = group_with_items(
            dir.path(),
            json!([{"id": "i1", "title": "Risky", "detail": "Do it", "acceptance": [], "tags": ["needs-approval"]}]),
        )
        .await;
        let item = groups.claim_next_ready("mock-run").await.unwrap().unwrap();
        let state = group_test_state(dir.path(), group_provider(false).await).await;
        run_group_item(state, groups.clone(), "mock-run".to_string(), item).await;
        let fetched = groups.item("mock-run", "i1").await.unwrap();
        assert_eq!(fetched["status"], json!("awaiting_approval"));
    }

    #[tokio::test]
    async fn group_item_with_failing_criterion_finishes_failed() {
        let dir = tempfile::tempdir().unwrap();
        let groups = group_with_items(
            dir.path(),
            json!([{"id": "i1", "title": "Write it", "detail": "Create the deliverable", "max_attempts": 1, "acceptance": [{"kind": "file_exists", "path": "proof.txt"}]}]),
        )
        .await;
        let item = groups.claim_next_ready("mock-run").await.unwrap().unwrap();
        let state = group_test_state(dir.path(), group_provider(false).await).await;
        run_group_item(state, groups.clone(), "mock-run".to_string(), item).await;
        let detail = groups.detail("mock-run", 0).await.unwrap();
        assert_eq!(detail["items"][0]["status"], "failed");
        assert!(
            detail["items"][0]["error"]
                .as_str()
                .unwrap_or_default()
                .contains("Acceptance verification failed")
        );
    }

    #[tokio::test]
    async fn group_item_with_passing_criterion_finishes_done() {
        let dir = tempfile::tempdir().unwrap();
        let groups = group_with_items(
            dir.path(),
            json!([{"id": "i1", "title": "Write it", "detail": "Create the deliverable", "max_attempts": 1, "acceptance": [{"kind": "file_exists", "path": "proof.txt"}]}]),
        )
        .await;
        // The runner evaluates acceptance against the project folder.
        std::fs::write(
            dir.path()
                .join("projects")
                .join("mock-run")
                .join("proof.txt"),
            "deliverable",
        )
        .unwrap();
        let item = groups.claim_next_ready("mock-run").await.unwrap().unwrap();
        let state = group_test_state(dir.path(), group_provider(false).await).await;
        run_group_item(state, groups.clone(), "mock-run".to_string(), item).await;
        let detail = groups.detail("mock-run", 0).await.unwrap();
        assert_eq!(detail["items"][0]["status"], "done");
        assert!(
            detail["items"][0]["result"]
                .as_str()
                .unwrap_or_default()
                .contains("Verification:")
        );
    }

    #[tokio::test]
    async fn group_item_with_manual_criterion_parks_for_owner() {
        let dir = tempfile::tempdir().unwrap();
        let groups = group_with_items(
            dir.path(),
            json!([{"id": "i1", "title": "Polish", "detail": "Make it pretty", "acceptance": [{"kind": "manual", "question": "Does it look right?"}]}]),
        )
        .await;
        let item = groups.claim_next_ready("mock-run").await.unwrap().unwrap();
        let state = group_test_state(dir.path(), group_provider(false).await).await;
        run_group_item(state, groups.clone(), "mock-run".to_string(), item).await;
        let fetched = groups.item("mock-run", "i1").await.unwrap();
        assert_eq!(fetched["status"], json!("awaiting_approval"));
    }

    #[tokio::test]
    async fn group_runner_skips_an_item_released_after_claim() {
        let dir = tempfile::tempdir().unwrap();
        let groups = group_with_one_ready_item(dir.path()).await;
        let item = groups.claim_next_ready("mock-run").await.unwrap().unwrap();
        groups
            .release_item("mock-run", "i1", "released before dispatch")
            .await
            .unwrap();
        let state = group_test_state(dir.path(), group_provider(false).await).await;
        run_group_item(state, groups.clone(), "mock-run".to_string(), item).await;
        let detail = groups.detail("mock-run", 30).await.unwrap();
        assert_eq!(detail["items"][0]["status"], "pending");
        assert!(detail["runs"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn group_runner_executes_a_ready_item_in_a_child_chat_with_mock_provider() {
        let dir = tempfile::tempdir().unwrap();
        let groups = group_with_one_ready_item(dir.path()).await;
        let item = groups.claim_next_ready("mock-run").await.unwrap().unwrap();
        let state = group_test_state(dir.path(), group_provider(false).await).await;
        run_group_item(state.clone(), groups.clone(), "mock-run".to_string(), item).await;

        let detail = groups.detail("mock-run", 30).await.unwrap();
        assert_eq!(detail["items"][0]["status"], "done");
        assert!(
            detail["items"][0]["result"]
                .as_str()
                .unwrap()
                .contains("Group item complete")
        );
        assert!(
            detail["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|event| event["kind"] == "item.done")
        );
        let chats = state.store.list_chats("ws-harness").await;
        assert_eq!(chats.len(), 1);
        let title = chats[0]["title"].as_str().unwrap();
        assert!(title.starts_with("Group:"), "title: {title}");
        assert!(title.contains("Developer"), "title: {title}");
        let chat_id = chats[0]["id"].as_str().unwrap();
        let expected = dir.path().join("real-work").to_string_lossy().to_string();
        let actual = state.store.chat_workspace_path(chat_id).await.unwrap();
        assert_eq!(actual.as_deref(), Some(expected.as_str()));
    }

    #[tokio::test]
    async fn group_runner_records_a_mock_provider_failure() {
        let dir = tempfile::tempdir().unwrap();
        let groups = group_with_one_ready_item(dir.path()).await;
        let item = groups.claim_next_ready("mock-run").await.unwrap().unwrap();
        let state = group_test_state(dir.path(), group_provider(true).await).await;
        run_group_item(state, groups.clone(), "mock-run".to_string(), item).await;

        let detail = groups.detail("mock-run", 30).await.unwrap();
        assert_eq!(detail["items"][0]["status"], "failed");
        assert!(
            detail["items"][0]["error"]
                .as_str()
                .unwrap()
                .contains("provider")
        );
        assert!(
            detail["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|event| event["kind"] == "item.failed")
        );
    }

    #[test]
    fn lists_files_skips_metadata_and_keeps_dirs_first() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src").join("main.rs"), "fn main() {}").unwrap();
        std::fs::write(root.join("README.md"), "hello").unwrap();
        std::fs::create_dir(root.join("node_modules")).unwrap();
        std::fs::write(root.join("node_modules").join("x.js"), "skip").unwrap();
        std::fs::create_dir(root.join(".agent-memory")).unwrap();
        std::fs::write(root.join(".agent-memory").join("project.md"), "memory").unwrap();

        let files = list_files(root.to_string_lossy().as_ref(), 8);
        let paths: Vec<&str> = files
            .iter()
            .map(|file| file["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths[0], "src");
        assert!(paths.contains(&"src/main.rs"));
        assert!(paths.contains(&"README.md"));
        assert!(!paths.contains(&".agent-memory/project.md"));
        assert!(!paths.contains(&"node_modules"));
    }

    #[tokio::test]
    async fn durable_agent_run_completes_and_notifies_parent() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::header;
        use axum::routing::post;

        async fn mock_provider(Json(_body): Json<Value>) -> Response {
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Child done\"}}]}

",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}

",
                "data: [DONE]

"
            );
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(body))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route("/chat/completions", post(mock_provider)),
            )
            .await
            .unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), format!("http://{address}")).await;
        let agents = AgentStore::open(dir.path()).await.unwrap();
        let parent_chat = state
            .store
            .create_chat(
                "ws-harness",
                dir.path().to_string_lossy().as_ref(),
                "Parent",
                "mock",
            )
            .await
            .unwrap();
        let child_chat = state
            .store
            .create_child_chat(
                "ws-harness",
                dir.path().to_string_lossy().as_ref(),
                "Child",
                "mock",
                parent_chat["id"].as_str().unwrap(),
            )
            .await
            .unwrap();
        let parent = agents
            .create_agent(
                "orchestrator",
                "orchestrator:test",
                None,
                parent_chat["id"].as_str().unwrap(),
                "ws-harness",
                "orchestrator",
                "Orchestrator",
                "Orch",
                "mock",
                0,
            )
            .await
            .unwrap();
        let child = agents
            .create_agent(
                "workspace",
                "workspace:ws-harness:developer",
                Some(&parent.id),
                child_chat["id"].as_str().unwrap(),
                "ws-harness",
                "developer",
                "Developer",
                "Dev",
                "mock",
                1,
            )
            .await
            .unwrap();
        agents
            .enqueue(
                Some(&parent.id),
                &child.id,
                "spawn",
                "do the work",
                "trigger",
                json!({}),
            )
            .await
            .unwrap();
        assert!(agents.claim(&child.id).await.unwrap());
        assert!(spawn_agent_run(state.clone(), agents.clone(), child.clone()).await);

        for _ in 0..100 {
            let status = agents.get(&child.id).await.unwrap().unwrap().status;
            if status == "completed" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let finished = agents.get(&child.id).await.unwrap().unwrap();
        assert_eq!(finished.status, "completed", "{:?}", finished.result);
        assert!(finished.result.contains("Child done"));
        let mut parent_result = false;
        for _ in 0..100 {
            let parent_messages = agents.messages_all(&parent.id).await.unwrap();
            if parent_messages
                .iter()
                .any(|message| message["kind"] == "result")
            {
                parent_result = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(parent_result);
    }

    #[tokio::test]
    async fn follow_up_run_injects_but_does_not_persist_internal_delegation_result() {
        use axum::body::Body;
        use axum::http::header;
        use axum::response::Response;
        use axum::routing::post;
        use axum::{Json, Router};

        async fn mock_provider(
            axum::extract::State(requests): axum::extract::State<Arc<Mutex<Vec<Value>>>>,
            Json(body): Json<Value>,
        ) -> Response {
            requests.lock().unwrap().push(body);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Woke\"}}]}

",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}

",
                "data: [DONE]

"
            );
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(body))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route("/chat/completions", post(mock_provider))
            .with_state(requests.clone());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let base_url = format!("http://{address}");
        write_mock_provider_config(dir.path(), &base_url);
        let provider = Provider::new(ProviderConfig {
            mode: "deepseek".to_string(),
            base_url,
            api_key: "test".to_string(),
            model: "mock".to_string(),
        })
        .unwrap();
        let config = Arc::new(ConfigStore::open(dir.path()));
        let mut provider_map = HashMap::new();
        provider_map.insert("opencode".to_string(), provider.clone());
        let providers = Arc::new(provider_map);
        let spaces = space_store::SpaceStore::new(store.clone()).await;
        let (permissions, _permission_rx) =
            permissions::build_permission_service(store.clone(), dir.path());
        let (forms, _forms_rx) = permissions::build_form_service();
        let state = ServerState {
            permissions,
            forms,
            store: store.clone(),
            provider,
            config,
            providers,
            provider_health: Arc::new(Mutex::new(HashMap::new())),
            questions: Arc::new(QuestionBroker::new()),
            runs: Arc::new(RunManager::default()),
            ptys: Arc::new(stark_tools::pty::PtyManager::new()),
            shells: stark_tools::shell::ShellManager::for_harness(dir.path()).await,
            persistent_ptys: persistent_pty_service(dir.path()),
            pty_tickets: Arc::default(),
            registry_cache: Arc::new(Mutex::new(None)),
            registry: WorkspaceRegistry::new(dir.path()),
            groups: GroupStore::new(dir.path().join("projects")),
            pairing: Arc::new(PairingStore::new(dir.path())),
            ui_state_path: dir.path().join("ui_state.json"),
            harness_root: dir.path().to_path_buf(),
            voice: None,
            spaces: spaces.clone(),
            event_feed: event_feed::EventFeed::new(spaces),
        };
        let _ = spawn_follow_up_run(
            state.clone(),
            RunTarget {
                chat_id: "wake-chat".to_string(),
                workspace_id: "ws-harness".to_string(),
                workspace: dir.path().to_path_buf(),
                scope: "orchestrator".to_string(),
                role: Some("Orchestrator".to_string()),
                model: "mock".to_string(),
                temperature: 0.0,
                depth: 0,
                agent_id: None,
                effective: effective_for(&state, "orchestrator", "orchestrator"),
            },
            "[DELEGATION RESULT] job done".to_string(),
        )
        .await;

        for _ in 0..100 {
            let history = store.history("wake-chat", 10).await.unwrap_or_default();
            if history.iter().any(|message| message.content == "Woke") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let history = store.history("wake-chat", 10).await.unwrap();
        assert!(
            !history
                .iter()
                .any(|message| message.content == "[DELEGATION RESULT] job done")
        );
        assert!(history.iter().any(|message| message.content == "Woke"));
        assert!(requests.lock().unwrap().iter().any(|request| {
            request["messages"].as_array().is_some_and(|messages| {
                messages.iter().any(|message| {
                    message["content"].as_str() == Some("[DELEGATION RESULT] job done")
                })
            })
        }));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn persistent_pty_routes_full_lifecycle() {
        // The transport spawns `stark-server pty-daemon` from
        // STARK_PTY_BIN; point it at the built server binary next to
        // the test binary (deps/ -> debug/).
        let exe = std::env::current_exe().unwrap();
        let server_bin = exe
            .parent()
            .and_then(|deps| deps.parent())
            .map(|debug| debug.join("stark-server.exe"));
        let Some(server_bin) = server_bin.filter(|path| path.exists()) else {
            eprintln!("skipping persistent PTY route test: no stark-server binary");
            return;
        };
        // SAFETY: unique env read by the PTY transport binary resolver.
        unsafe { std::env::set_var("STARK_PTY_BIN", &server_bin) };

        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let body_text = |resp: Response| async move {
            let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .unwrap_or_default();
            String::from_utf8_lossy(&bytes).into_owned()
        };

        let created = persistent_pty_create_handler(
            State(state.clone()),
            Path("chat-route".to_string()),
            Json(PersistentPtyCreateRequest {
                command: Some("cmd".to_string()),
                args: vec!["/C".to_string(), "echo route-ok".to_string()],
                cwd: None,
                title: "route-test".to_string(),
                env: Default::default(),
                size: None,
            }),
        )
        .await;
        assert_eq!(created.status(), StatusCode::OK);
        let created_body: Value = serde_json::from_str(&body_text(created).await).unwrap();
        let pty_id = created_body["data"]["id"].as_str().unwrap().to_string();
        assert!(pty_id.starts_with("pty_persistent_"), "{pty_id}");

        let listed =
            persistent_pty_list_handler(State(state.clone()), Path("chat-route".to_string())).await;
        assert_eq!(listed.status(), StatusCode::OK);
        let listed_body: Value = serde_json::from_str(&body_text(listed).await).unwrap();
        assert_eq!(listed_body["data"].as_array().unwrap().len(), 1);

        // Attach as controller first (upstream: create alone does not
        // make the terminal the session's current one for `read`).
        let mut attachment = state
            .persistent_ptys
            .attach(
                &pty_id,
                stark_tools::persistent_pty::AttachInput {
                    cursor: 0,
                    attachment_id: "route-test-attachment".to_string(),
                    role: stark_tools::persistent_pty::AttachmentRole::Controller,
                    takeover: false,
                },
            )
            .await
            .expect("attach controller");
        // Read polls until the echo lands in the retained rows.
        let mut read_text = String::new();
        for _ in 0..30 {
            let read = persistent_pty_read_handler(
                State(state.clone()),
                Path("chat-route".to_string()),
                Query(PtyReadQuery { lines: Some(20) }),
            )
            .await;
            assert_eq!(read.status(), StatusCode::OK);
            let body: Value = serde_json::from_str(&body_text(read).await).unwrap();
            read_text = body["data"]["screen"]["text"]
                .as_str()
                .unwrap_or("")
                .to_string();
            if read_text.contains("route-ok") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(read_text.contains("route-ok"), "read text: {read_text:?}");
        attachment.detach();

        // Connect token: header gate + issue.
        let mut headers = HeaderMap::new();
        headers.insert("x-opencode-ticket", HeaderValue::from_static("1"));
        let token = persistent_pty_connect_token_handler(
            State(state.clone()),
            Path(pty_id.clone()),
            headers,
        )
        .await;
        assert_eq!(token.status(), StatusCode::OK);
        let token_body: Value = serde_json::from_str(&body_text(token).await).unwrap();
        let ticket = token_body["data"]["ticket"].as_str().unwrap().to_string();
        assert!(!ticket.is_empty());
        assert!(
            state
                .pty_tickets
                .consume_for(PTY_TICKET_KIND_PERSISTENT, &ticket, &pty_id)
        );
        // Single-use: second consume fails.
        assert!(
            !state
                .pty_tickets
                .consume_for(PTY_TICKET_KIND_PERSISTENT, &ticket, &pty_id)
        );

        let removed =
            persistent_pty_remove_handler(State(state.clone()), Path(pty_id.clone())).await;
        assert_eq!(removed.status(), StatusCode::NO_CONTENT);
        let gone = persistent_pty_get_handler(State(state.clone()), Path(pty_id.clone())).await;
        assert_eq!(
            gone.status(),
            StatusCode::NOT_FOUND,
            "body: {}",
            body_text(gone).await
        );
        let _ = state.persistent_ptys.shutdown().await;
    }

    #[tokio::test]
    async fn session_routes_crud_fork_export_import_round_trip() {
        use stark_store::rollout::{ResponseItemPayload, RolloutItem};

        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;

        // Create (idempotent by id).
        let created = session_create_handler(
            State(state.clone()),
            Json(SessionCreateRequest {
                id: Some("ses-route-1".to_string()),
                parent_id: None,
                title: Some("Route session".to_string()),
                agent: Some("developer".to_string()),
                model: None,
                location: Some(json!({"directory": work.to_string_lossy()})),
                metadata: None,
                permissions: None,
            }),
        )
        .await;
        assert_eq!(created.status(), StatusCode::OK);
        let created_body = axum::body::to_bytes(created.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let created_value: Value = serde_json::from_slice(&created_body).unwrap();
        assert_eq!(created_value["data"]["id"], "ses-route-1");
        assert_eq!(created_value["data"]["agent"], "developer");

        let again = session_create_handler(
            State(state.clone()),
            Json(SessionCreateRequest {
                id: Some("ses-route-1".to_string()),
                parent_id: None,
                title: Some("Changed".to_string()),
                agent: None,
                model: None,
                location: None,
                metadata: None,
                permissions: None,
            }),
        )
        .await;
        assert_eq!(again.status(), StatusCode::OK);

        // Seed a rollout: user + assistant + tokens.
        let mut writer = stark_store::rollout::RolloutWriter::open(
            dir.path(),
            "ses-route-1",
            "ws-harness",
            &work,
            "mock",
        )
        .await
        .unwrap();
        writer
            .append(RolloutItem::ResponseItem {
                payload: ResponseItemPayload::Message {
                    id: Some("m-user-1".to_string()),
                    role: "user".to_string(),
                    content: json!("hello there"),
                    provider: None,
                    model: None,
                    stop_reason: None,
                },
                metadata: None,
            })
            .await
            .unwrap();
        writer
            .append(RolloutItem::ResponseItem {
                payload: ResponseItemPayload::Message {
                    id: Some("m-asst-1".to_string()),
                    role: "assistant".to_string(),
                    content: json!("general reply"),
                    provider: Some("mock-provider".to_string()),
                    model: Some("mock-model".to_string()),
                    stop_reason: None,
                },
                metadata: None,
            })
            .await
            .unwrap();
        writer
            .append(RolloutItem::TokenUsageRecord {
                payload: stark_store::rollout::TokenUsagePayload {
                    input_tokens: 11,
                    output_tokens: 7,
                    cached_tokens: Some(2),
                    reasoning_tokens: Some(3),
                    total_tokens: None,
                    cost: Some(0.5),
                    source: None,
                },
            })
            .await
            .unwrap();
        drop(writer);

        // Message list + get.
        let listed = session_messages_handler(
            State(state.clone()),
            Path("ses-route-1".to_string()),
            Query(SessionMessagesQuery::default()),
        )
        .await;
        assert_eq!(listed.status(), StatusCode::OK);
        let listed_body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let listed_value: Value = serde_json::from_slice(&listed_body).unwrap();
        let messages = listed_value["data"].as_array().unwrap();
        assert_eq!(messages.len(), 2, "{listed_value}");
        // Default order is desc: assistant first.
        assert_eq!(messages[0]["type"], "assistant");
        assert_eq!(messages[0]["tokens"]["input"], 11);
        assert_eq!(messages[0]["cost"], 0.5);

        let single = session_message_get_handler(
            State(state.clone()),
            Path(("ses-route-1".to_string(), "m-user-1".to_string())),
        )
        .await;
        assert_eq!(single.status(), StatusCode::OK);

        // List sessions contains it.
        let listed_sessions =
            session_list_handler(State(state.clone()), Query(SessionListQuery::default())).await;
        assert_eq!(listed_sessions.status(), StatusCode::OK);

        // Wait returns immediately (idle).
        let waited =
            session_wait_handler(State(state.clone()), Path("ses-route-1".to_string())).await;
        assert_eq!(waited.status(), StatusCode::NO_CONTENT);

        // Fork.
        let forked = session_fork_handler(
            State(state.clone()),
            Path("ses-route-1".to_string()),
            Json(json!({})),
        )
        .await;
        assert_eq!(forked.status(), StatusCode::OK);
        let fork_body = axum::body::to_bytes(forked.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let fork_value: Value = serde_json::from_slice(&fork_body).unwrap();
        let fork_id = fork_value["data"]["id"].as_str().unwrap().to_string();
        assert_ne!(fork_id, "ses-route-1");

        // Export -> import round trip under a new id.
        let exported = session_export_handler(
            State(state.clone()),
            Path("ses-route-1".to_string()),
            Query(SessionExportQuery::default()),
        )
        .await;
        assert_eq!(exported.status(), StatusCode::OK);
        let export_body = axum::body::to_bytes(exported.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let mut transfer: Value = serde_json::from_slice(&export_body).unwrap();
        transfer["data"]["info"]["id"] = json!("ses-imported");
        // Import payload shape is {info, messages, location?} at top level.
        let payload = transfer["data"].clone();
        let imported = session_import_handler(State(state.clone()), Json(payload.clone())).await;
        assert_eq!(imported.status(), StatusCode::OK, "{imported:?}");
        let imported_again = session_import_handler(State(state.clone()), Json(payload)).await;
        assert_eq!(imported_again.status(), StatusCode::CONFLICT);

        let imported_messages = session_messages_handler(
            State(state.clone()),
            Path("ses-imported".to_string()),
            Query(SessionMessagesQuery {
                order: Some("asc".to_string()),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(imported_messages.status(), StatusCode::OK);
        let imported_body = axum::body::to_bytes(imported_messages.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let imported_value: Value = serde_json::from_slice(&imported_body).unwrap();
        assert_eq!(imported_value["data"].as_array().unwrap().len(), 2);

        // Remove root also removes fork/imported? No — fork is not a
        // child (parent_chat_id unset by fork_chat), imported has no
        // parent either. Removing the root returns 204 and get 404s.
        let removed =
            session_remove_handler(State(state.clone()), Path("ses-route-1".to_string())).await;
        assert_eq!(removed.status(), StatusCode::NO_CONTENT);
        let gone = session_get_handler(State(state.clone()), Path("ses-route-1".to_string())).await;
        assert_eq!(gone.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn blob_routes_create_read_range_update_delete() {
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let body_text = |resp: Response| async move {
            let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .unwrap_or_default();
            String::from_utf8_lossy(&bytes).into_owned()
        };

        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        let created = blob_create_handler(
            State(state.clone()),
            Query(BlobCreateQuery {
                name: Some("greeting.txt".to_string()),
                session_id: None,
            }),
            headers.clone(),
            axum::body::Bytes::from_static(b"hello blob world"),
        )
        .await;
        assert_eq!(created.status(), StatusCode::OK);
        let created_body: Value = serde_json::from_str(&body_text(created).await).unwrap();
        let hash = created_body["data"]["hash"].as_str().unwrap().to_string();
        assert_eq!(created_body["data"]["name"], "greeting.txt");
        assert_eq!(created_body["data"]["bytes"], 16);

        // Dedup: same bytes -> same hash.
        let dup = blob_create_handler(
            State(state.clone()),
            Query(BlobCreateQuery::default()),
            headers.clone(),
            axum::body::Bytes::from_static(b"hello blob world"),
        )
        .await;
        assert_eq!(dup.status(), StatusCode::OK);
        let dup_body: Value = serde_json::from_str(&body_text(dup).await).unwrap();
        assert_eq!(dup_body["data"]["hash"], hash);

        // Content + range + etag.
        let content =
            blob_content_handler(State(state.clone()), Path(hash.clone()), headers.clone()).await;
        assert_eq!(content.status(), StatusCode::OK);
        assert_eq!(content.headers()["etag"], format!("\"{hash}\""));
        assert_eq!(body_text(content).await, "hello blob world");

        let mut range_headers = headers.clone();
        range_headers.insert(header::RANGE, HeaderValue::from_static("bytes=6-9"));
        let ranged =
            blob_content_handler(State(state.clone()), Path(hash.clone()), range_headers).await;
        assert_eq!(ranged.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(ranged.headers()["content-range"], "bytes 6-9/16");
        assert_eq!(body_text(ranged).await, "blob");

        let mut bad_range = headers.clone();
        bad_range.insert(header::RANGE, HeaderValue::from_static("bytes=99-100"));
        let unsat = blob_content_handler(State(state.clone()), Path(hash.clone()), bad_range).await;
        assert_eq!(unsat.status(), StatusCode::RANGE_NOT_SATISFIABLE);

        // Update metadata, then delete.
        let updated = blob_update_handler(
            State(state.clone()),
            Path(hash.clone()),
            Json(json!({"metadata": {"source": "test"}})),
        )
        .await;
        assert_eq!(updated.status(), StatusCode::OK);
        let updated_body: Value = serde_json::from_str(&body_text(updated).await).unwrap();
        assert_eq!(updated_body["data"]["metadata"]["source"], "test");

        let listed = blob_list_handler(
            State(state.clone()),
            Query(BlobListQuery {
                mime: Some("text/".to_string()),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(listed.status(), StatusCode::OK);
        let listed_body: Value = serde_json::from_str(&body_text(listed).await).unwrap();
        assert_eq!(listed_body["data"].as_array().unwrap().len(), 1);

        let removed = blob_remove_handler(State(state.clone()), Path(hash.clone())).await;
        assert_eq!(removed.status(), StatusCode::NO_CONTENT);
        let gone = blob_get_handler(State(state.clone()), Path(hash)).await;
        assert_eq!(gone.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn session_tier2_routes_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;

        let created = session_create_handler(
            State(state.clone()),
            Json(SessionCreateRequest {
                id: Some("ses-tier2".to_string()),
                parent_id: None,
                title: Some("Tier2".to_string()),
                agent: None,
                model: None,
                location: Some(json!({"directory": work.to_string_lossy()})),
                metadata: None,
                permissions: None,
            }),
        )
        .await;
        assert_eq!(created.status(), StatusCode::OK);

        // Interrupt while idle: interrupted=false.
        let interrupted = session_interrupt_handler(
            State(state.clone()),
            Path("ses-tier2".to_string()),
            Query(std::collections::HashMap::new()),
        )
        .await;
        assert_eq!(interrupted.status(), StatusCode::OK);
        let body = axum::body::to_bytes(interrupted.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["interrupted"], false);

        // Agent + model switch.
        let switched = session_switch_agent_handler(
            State(state.clone()),
            Path("ses-tier2".to_string()),
            Json(json!({"agent": "developer"})),
        )
        .await;
        assert_eq!(switched.status(), StatusCode::NO_CONTENT);
        let modeled = session_switch_model_handler(
            State(state.clone()),
            Path("ses-tier2".to_string()),
            Json(json!({"model": {"providerID": "mock", "id": "m1", "variant": "low"}})),
        )
        .await;
        assert_eq!(modeled.status(), StatusCode::NO_CONTENT);
        let row = state.store.get_chat("ses-tier2").await.unwrap().unwrap();
        assert_eq!(row["agentKey"], "developer");
        assert_eq!(row["model"], "mock/m1#low");

        // Switches record agent-switched / model-switched messages;
        // repeating the same switch is an upstream no-op.
        let messages = map_rollout_messages(&state.harness_root, "ses-tier2");
        let agent_switched: Vec<&Value> = messages
            .iter()
            .filter(|message| message["type"] == "agent-switched")
            .collect();
        assert_eq!(agent_switched.len(), 1, "{messages:?}");
        assert_eq!(agent_switched[0]["agent"], "developer");
        let model_switched: Vec<&Value> = messages
            .iter()
            .filter(|message| message["type"] == "model-switched")
            .collect();
        assert_eq!(model_switched.len(), 1, "{messages:?}");
        assert_eq!(model_switched[0]["model"]["providerID"], "mock");
        assert_eq!(model_switched[0]["model"]["id"], "m1");
        assert_eq!(model_switched[0]["model"]["variant"], "low");
        let switched_again = session_switch_agent_handler(
            State(state.clone()),
            Path("ses-tier2".to_string()),
            Json(json!({"agent": "developer"})),
        )
        .await;
        assert_eq!(switched_again.status(), StatusCode::NO_CONTENT);
        let modeled_again = session_switch_model_handler(
            State(state.clone()),
            Path("ses-tier2".to_string()),
            Json(json!({"model": {"providerID": "mock", "id": "m1", "variant": "low"}})),
        )
        .await;
        assert_eq!(modeled_again.status(), StatusCode::NO_CONTENT);
        let messages = map_rollout_messages(&state.harness_root, "ses-tier2");
        assert_eq!(
            messages
                .iter()
                .filter(|message| message["type"] == "agent-switched")
                .count(),
            1
        );
        assert_eq!(
            messages
                .iter()
                .filter(|message| message["type"] == "model-switched")
                .count(),
            1
        );

        // Second switches carry the stored values as `previous`.
        let switched = session_switch_agent_handler(
            State(state.clone()),
            Path("ses-tier2".to_string()),
            Json(json!({"agent": "reviewer"})),
        )
        .await;
        assert_eq!(switched.status(), StatusCode::NO_CONTENT);
        let modeled = session_switch_model_handler(
            State(state.clone()),
            Path("ses-tier2".to_string()),
            Json(json!({"model": {"providerID": "mock", "id": "m2"}})),
        )
        .await;
        assert_eq!(modeled.status(), StatusCode::NO_CONTENT);
        let messages = map_rollout_messages(&state.harness_root, "ses-tier2");
        let agent_switched: Vec<&Value> = messages
            .iter()
            .filter(|message| message["type"] == "agent-switched")
            .collect();
        assert_eq!(agent_switched.len(), 2, "{messages:?}");
        assert_eq!(agent_switched[1]["agent"], "reviewer");
        assert_eq!(agent_switched[1]["previous"], "developer");
        let model_switched: Vec<&Value> = messages
            .iter()
            .filter(|message| message["type"] == "model-switched")
            .collect();
        assert_eq!(model_switched.len(), 2, "{messages:?}");
        assert_eq!(model_switched[1]["model"]["id"], "m2");
        assert_eq!(model_switched[1]["previous"]["providerID"], "mock");
        assert_eq!(model_switched[1]["previous"]["id"], "m1");
        assert_eq!(model_switched[1]["previous"]["variant"], "low");

        // Locked-writer fallback: while a writer is held (a live run),
        // a switch appends unlocked with a strictly increasing
        // ordinal, and the held writer's next append skips past it.
        let row = state.store.get_chat("ses-tier2").await.unwrap().unwrap();
        let workspace_id = row["workspaceId"]
            .as_str()
            .unwrap_or("ws-harness")
            .to_string();
        let mut held_writer = stark_store::rollout::RolloutWriter::open(
            &state.harness_root,
            "ses-tier2",
            &workspace_id,
            &work,
            "mock/m2",
        )
        .await
        .expect("hold writer");
        let switched = session_switch_agent_handler(
            State(state.clone()),
            Path("ses-tier2".to_string()),
            Json(json!({"agent": "developer"})),
        )
        .await;
        assert_eq!(switched.status(), StatusCode::NO_CONTENT);
        held_writer
            .append(stark_store::rollout::RolloutItem::ResponseItem {
                payload: stark_store::rollout::ResponseItemPayload::Message {
                    id: None,
                    role: "user".to_string(),
                    content: json!("after fallback"),
                    provider: None,
                    model: None,
                    stop_reason: None,
                },
                metadata: None,
            })
            .await
            .expect("append after fallback");
        drop(held_writer);
        let rollout_path = stark_store::rollout::find_rollout(&state.harness_root, "ses-tier2")
            .expect("rollout exists");
        let raw = std::fs::read_to_string(&rollout_path).unwrap();
        let ordinals: Vec<u64> = raw
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|line| line.get("ordinal").and_then(Value::as_u64))
            .collect();
        assert!(
            ordinals.windows(2).all(|pair| pair[0] < pair[1]),
            "ordinals must strictly increase: {ordinals:?}"
        );
        let messages = map_rollout_messages(&state.harness_root, "ses-tier2");
        assert_eq!(
            messages
                .iter()
                .filter(|message| {
                    message["type"] == "agent-switched"
                        && message["agent"] == "developer"
                        && message["previous"] == "reviewer"
                })
                .count(),
            1,
            "{messages:?}"
        );

        // View watermark + environment overlay.
        let viewed = session_view_handler(
            State(state.clone()),
            Path("ses-tier2".to_string()),
            Json(json!({"idle": 1_700_000_000_000i64})),
        )
        .await;
        assert_eq!(viewed.status(), StatusCode::NO_CONTENT);
        let envd = session_environment_handler(
            State(state.clone()),
            Path("ses-tier2".to_string()),
            Json(json!({"variables": {"STARK_TEST_ENV": "yes"}})),
        )
        .await;
        assert_eq!(envd.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            state
                .store
                .session_environment("ses-tier2")
                .await
                .unwrap()
                .get("STARK_TEST_ENV")
                .map(String::as_str),
            Some("yes")
        );

        // Session move records a location-switched message and
        // publishes session.moved on the global feed.
        let (feed_id, mut feed_rx) = state.event_feed.subscribe(None);
        let pre_move_id = state.store.get_chat("ses-tier2").await.unwrap().unwrap()["workspaceId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let subdir = work.join("sub");
        std::fs::create_dir_all(&subdir).unwrap();
        let moved = session_move_handler(
            State(state.clone()),
            Path("ses-tier2".to_string()),
            Json(json!({"directory": subdir.to_string_lossy()})),
        )
        .await;
        assert_eq!(moved.status(), StatusCode::NO_CONTENT);
        let messages = map_rollout_messages(&state.harness_root, "ses-tier2");
        let location_switched: Vec<&Value> = messages
            .iter()
            .filter(|message| message["type"] == "location-switched")
            .collect();
        assert_eq!(location_switched.len(), 1, "{messages:?}");
        let directory = location_switched[0]["location"]["directory"]
            .as_str()
            .unwrap()
            .replace('\\', "/");
        assert!(directory.ends_with("/sub"), "{location_switched:?}");
        let previous_directory = location_switched[0]["previous"]["location"]["directory"]
            .as_str()
            .unwrap()
            .replace('\\', "/");
        assert_eq!(
            previous_directory,
            work.to_string_lossy().replace('\\', "/")
        );
        let post_move_id = state.store.get_chat("ses-tier2").await.unwrap().unwrap()["workspaceId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(!post_move_id.is_empty(), "{location_switched:?}");
        assert_eq!(location_switched[0]["projectID"], json!(post_move_id));
        assert_eq!(
            location_switched[0]["previous"]["projectID"],
            json!(pre_move_id)
        );
        let mut saw_moved = false;
        for _ in 0..20 {
            let frame =
                match tokio::time::timeout(std::time::Duration::from_millis(200), feed_rx.recv())
                    .await
                {
                    Ok(Some(frame)) => frame,
                    _ => break,
                };
            let parsed: Value = serde_json::from_str(&frame).unwrap_or(Value::Null);
            if parsed["type"] == "session.moved" {
                assert_eq!(parsed["data"]["sessionID"], "ses-tier2", "{frame}");
                assert!(
                    parsed["data"]["location"]["directory"]
                        .as_str()
                        .unwrap_or_default()
                        .replace('\\', "/")
                        .ends_with("/sub"),
                    "{frame}"
                );
                assert_eq!(parsed["data"]["projectID"], json!(post_move_id), "{frame}");
                saw_moved = true;
                break;
            }
        }
        state.event_feed.unsubscribe(&feed_id);
        assert!(saw_moved, "session.moved not on global feed");
        // History replay lowers the switch to a user message
        // (upstream to-llm-message semantics).
        let rollout_path =
            stark_store::rollout::find_rollout(&state.harness_root, "ses-tier2").unwrap();
        let entries = stark_core::history::entries_from_rollout(
            &stark_store::rollout::read_rollout(&rollout_path),
        );
        assert!(
            entries.iter().any(|entry| matches!(
                &entry.kind,
                stark_core::history::EntryKind::User { text, .. }
                    if text.contains("The working directory has been changed to")
                        && text.replace('\\', "/").ends_with("/sub.")
            )),
            "{entries:?}"
        );

        // Instruction entries: put/list/remove + size limit.
        let put = session_instruction_entry_put_handler(
            State(state.clone()),
            Path(("ses-tier2".to_string(), "ctx".to_string())),
            Json(json!({"value": {"a": 1}})),
        )
        .await;
        assert_eq!(put.status(), StatusCode::NO_CONTENT);
        let listed = session_instruction_entries_handler(
            State(state.clone()),
            Path("ses-tier2".to_string()),
        )
        .await;
        assert_eq!(listed.status(), StatusCode::OK);
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["data"][0]["key"], "ctx");
        assert_eq!(value["data"][0]["value"]["a"], 1);
        let big = session_instruction_entry_put_handler(
            State(state.clone()),
            Path(("ses-tier2".to_string(), "big".to_string())),
            Json(json!({"value": "x".repeat(300 * 1024)})),
        )
        .await;
        assert_eq!(big.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let removed = session_instruction_entry_remove_handler(
            State(state.clone()),
            Path(("ses-tier2".to_string(), "ctx".to_string())),
        )
        .await;
        assert_eq!(removed.status(), StatusCode::NO_CONTENT);

        // Compact + synthetic admissions.
        let compact = session_compact_handler(
            State(state.clone()),
            Path("ses-tier2".to_string()),
            Json(json!({})),
        )
        .await;
        assert_eq!(compact.status(), StatusCode::OK);
        let synthetic = session_synthetic_handler(
            State(state.clone()),
            Path("ses-tier2".to_string()),
            Json(json!({"id": "syn-1", "text": "note for the model"})),
        )
        .await;
        assert_eq!(synthetic.status(), StatusCode::OK);
        // Same synthetic ID in the same session is idempotent (first
        // admission wins, upstream inbox semantics).
        let synthetic_again = session_synthetic_handler(
            State(state.clone()),
            Path("ses-tier2".to_string()),
            Json(json!({"id": "syn-1", "text": "duplicate"})),
        )
        .await;
        assert_eq!(synthetic_again.status(), StatusCode::OK);

        // Command template from the (post-move) workspace
        // .opencode/commands dir.
        let commands_dir = subdir.join(".opencode").join("commands");
        std::fs::create_dir_all(&commands_dir).unwrap();
        std::fs::write(commands_dir.join("greet.md"), "Say hello to $ARGUMENTS").unwrap();
        let commanded = session_command_handler(
            State(state.clone()),
            Path("ses-tier2".to_string()),
            Json(json!({"name": "greet", "text": "world"})),
        )
        .await;
        assert_eq!(commanded.status(), StatusCode::NO_CONTENT);
        let unknown = session_command_handler(
            State(state.clone()),
            Path("ses-tier2".to_string()),
            Json(json!({"name": "nope"})),
        )
        .await;
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

        // Built-in /init template: ${path} substituted, $ARGUMENTS replaced.
        let init = session_command_handler(
            State(state.clone()),
            Path("ses-tier2".to_string()),
            Json(json!({"name": "init", "text": "focus on tests"})),
        )
        .await;
        assert_eq!(init.status(), StatusCode::NO_CONTENT);
        let inputs = state.store.list_inputs("ses-tier2").await.unwrap();
        let rendered = inputs
            .iter()
            .map(|row| row.body.clone())
            .find(|body| body.contains("Create or update `AGENTS.md`"))
            .expect("init prompt admitted");
        assert!(!rendered.contains("${path}"), "{rendered}");
        assert!(rendered.contains("focus on tests"), "{rendered}");

        // Background endpoint accepts without a running job.
        let backgrounded =
            session_background_handler(State(state.clone()), Path("ses-tier2".to_string())).await;
        assert_eq!(backgrounded.status(), StatusCode::NO_CONTENT);

        // Shell endpoint creates a record for the session.
        let shelled = session_shell_handler(
            State(state.clone()),
            Path("ses-tier2".to_string()),
            Json(json!({"command": "echo tier2-shell"})),
        )
        .await;
        assert_eq!(shelled.status(), StatusCode::NO_CONTENT);
        let shells = state
            .shells
            .list_by_session("ses-tier2", 10)
            .await
            .unwrap_or_default();
        assert_eq!(shells.len(), 1, "{shells:?}");
    }

    #[tokio::test]
    async fn integration_credential_routes_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;

        // Seed a well-known source directly in the harness store file.
        let seeded = json!({
            "sources": ["https://example.invalid"],
            "manifests": {"https://example.invalid": {"auth": {"command": ["login-cmd"], "env": "TOKEN"}}},
            "configs": {}
        });
        let wk_path = state
            .harness_root
            .join(".deep_agents")
            .join("wellknown.json");
        tokio::fs::create_dir_all(wk_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&wk_path, seeded.to_string())
            .await
            .unwrap();

        let listed = integration_list_handler(State(state.clone())).await;
        let data = &listed["data"];
        let info = data
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == "https://example.invalid")
            .expect("wellknown integration listed");
        assert_eq!(info["name"], "example.invalid");
        assert_eq!(info["methods"][0]["type"], "command");
        assert_eq!(info["connections"].as_array().unwrap().len(), 0);

        // Unknown integration: connect/key 404s.
        let missing = integration_connect_key_handler(
            State(state.clone()),
            Path("nope".to_string()),
            Json(json!({"key": "sk-x"})),
        )
        .await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        // connect/key stores an active key credential.
        let connected = integration_connect_key_handler(
            State(state.clone()),
            Path("https://example.invalid".to_string()),
            Json(json!({"key": "sk-test", "label": "Main"})),
        )
        .await;
        assert_eq!(connected.status(), StatusCode::NO_CONTENT);

        let creds = credential_list_handler(State(state.clone())).await;
        assert_eq!(creds["data"].as_array().unwrap().len(), 1);
        let credential = &creds["data"][0];
        assert_eq!(credential["label"], "Main");
        assert_eq!(credential["active"], true);
        assert_eq!(credential["value"]["key"], "sk-test");
        let credential_id = credential["id"].as_str().unwrap().to_string();

        // Duplicate-id create conflicts (409).
        let dup = credential_create_handler(
            State(state.clone()),
            Json(json!({
                "id": credential_id,
                "integrationID": "https://example.invalid",
                "value": {"type": "key", "key": "sk-other"},
            })),
        )
        .await;
        assert_eq!(dup.status(), StatusCode::CONFLICT);

        // Second credential, activate flips, remove deletes.
        let second = credential_create_handler(
            State(state.clone()),
            Json(json!({
                "integrationID": "https://example.invalid",
                "label": "Second",
                "value": {"type": "key", "key": "sk-2"},
                "activate": false,
            })),
        )
        .await;
        assert_eq!(second.status(), StatusCode::OK);
        let second_id = state
            .store
            .credential_list()
            .await
            .unwrap()
            .into_iter()
            .find(|record| record.label == "Second")
            .unwrap()
            .id;
        let activated =
            credential_activate_handler(State(state.clone()), Path(second_id.clone())).await;
        assert_eq!(activated.status(), StatusCode::NO_CONTENT);
        let active = state
            .store
            .credential_active("https://example.invalid")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(active.id, second_id);
        // Connections reflect credentials with method key.
        let info = stark_core::integrations::get_integration(
            &state.store,
            &state.harness_root,
            "https://example.invalid",
        )
        .await
        .unwrap();
        assert_eq!(info["connections"].as_array().unwrap().len(), 2);
        assert_eq!(info["connections"][0]["method"], "key");

        let removed =
            credential_remove_handler(State(state.clone()), Path(second_id.clone())).await;
        assert_eq!(removed.status(), StatusCode::NO_CONTENT);
        let removed_again = credential_remove_handler(State(state.clone()), Path(second_id)).await;
        assert_eq!(removed_again.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn automation_routes_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;

        // Create via the parity route (every 1 hour prompt).
        let created = automation_create_handler(
            State(state.clone()),
            Json(json!({
                "name": "hourly check",
                "trigger": {"type": "every", "every": "1 hour", "tz": "UTC"},
                "action": {"type": "prompt", "prompt": "check the thing"},
            })),
        )
        .await;
        assert_eq!(created.status(), StatusCode::OK, "{created:?}");
        let body = axum::body::to_bytes(created.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let id = value["data"]["id"].as_str().unwrap().to_string();
        assert!(id.starts_with("aut_"), "{id}");
        assert_eq!(value["data"]["status"], "active");
        assert_eq!(value["data"]["trigger"]["type"], "every");

        // Event triggers are refused over HTTP.
        let refused = automation_create_handler(
            State(state.clone()),
            Json(json!({
                "name": "evt",
                "trigger": {"type": "event", "server": "s", "event": "e"},
                "action": {"type": "prompt", "prompt": "x"},
            })),
        )
        .await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);

        // List + get.
        let listed = automation_list_handler(
            State(state.clone()),
            Query(std::collections::HashMap::new()),
        )
        .await;
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["data"].as_array().unwrap().len(), 1);

        // Pause → paused; resume → active; run stamps retry_at.
        let paused = automation_pause_handler(State(state.clone()), Path(id.clone())).await;
        assert_eq!(paused.status(), StatusCode::OK);
        let body = axum::body::to_bytes(paused.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["data"]["status"], "paused");

        let resumed = automation_resume_handler(State(state.clone()), Path(id.clone())).await;
        assert_eq!(resumed.status(), StatusCode::OK);
        let ran = automation_run_handler(State(state.clone()), Path(id.clone())).await;
        assert_eq!(ran.status(), StatusCode::OK);

        // Update trigger to 30 minutes.
        let updated = automation_update_handler(
            State(state.clone()),
            Path(id.clone()),
            Json(json!({"trigger": {"type": "every", "every": "30 minutes", "tz": "UTC"}})),
        )
        .await;
        assert_eq!(updated.status(), StatusCode::OK);
        let body = axum::body::to_bytes(updated.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["data"]["trigger"]["every"], "30 minutes");

        // Delete removes for good.
        let deleted = automation_delete_handler(State(state.clone()), Path(id.clone())).await;
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
        let gone = automation_get_handler(State(state.clone()), Path(id.clone())).await;
        assert_eq!(gone.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn push_routes_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        // NIST P-256 base point as a fixed valid uncompressed key.
        let phone_key = "BGsX0fLhLEJH+Lzm5WOkQPJ3A32BLeszoPShOUXYmMKWT+NC4v4af5uO5+tKfA+eFivOM1drMV7Oy7ZAaDe/UfU=";
        let device_id = "11111111-2222-3333-4444-555555555555";
        let future = chrono::Utc::now().timestamp_millis() + 3_600_000;
        let registered = push_device_register_handler(
            State(state.clone()),
            Path(device_id.to_string()),
            Json(json!({
                "callbackURL": "https://relay.example/push",
                "expiresAt": future,
                "publicKey": phone_key,
                "platform": "android",
                "name": "Phone",
            })),
        )
        .await;
        assert_eq!(registered.status(), StatusCode::OK);
        let body = axum::body::to_bytes(registered.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let server_key = value["data"]["publicKey"].as_str().expect("server key");
        assert_eq!(server_key.len(), 88);

        // Bad callback URL rejected.
        let bad = push_device_register_handler(
            State(state.clone()),
            Path("22222222-2222-3333-4444-555555555555".to_string()),
            Json(json!({
                "callbackURL": "http://relay.example/push",
                "expiresAt": future,
                "publicKey": phone_key,
                "platform": "ios",
                "name": "Phone",
            })),
        )
        .await;
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        // Info lists the device without callback URL or keys.
        let info = push_get_handler(State(state.clone())).await;
        let body = axum::body::to_bytes(info.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains(device_id), "{text}");
        assert!(!text.contains("callbackURL"), "{text}");
        assert!(!text.contains(server_key), "{text}");

        // Session bell + settings round-trip.
        let bell = push_session_set_handler(
            State(state.clone()),
            Path("ses-1".to_string()),
            Json(json!({"level": "attention"})),
        )
        .await;
        assert_eq!(bell.status(), StatusCode::OK);
        let settings =
            push_settings_handler(State(state.clone()), Json(json!({"paused": true}))).await;
        assert_eq!(settings.status(), StatusCode::OK);

        // Remove device.
        let removed =
            push_device_remove_handler(State(state.clone()), Path(device_id.to_string())).await;
        assert_eq!(removed.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn machine_routes_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("hello.txt"), "hello world").unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;

        // Invalid names rejected (local reserved, too short, uppercase).
        for bad in ["local", "a", "GPU"] {
            let rejected = machines::machine_add_handler(
                State(state.clone()),
                Json(json!({"name": bad, "reach": []})),
            )
            .await;
            assert_eq!(rejected.status(), StatusCode::BAD_REQUEST, "{bad}");
        }

        let added = machines::machine_add_handler(
            State(state.clone()),
            Json(json!({
                "name": "gpu-rt",
                "reach": [{"type": "url", "url": "https://relay.example:4000"}],
            })),
        )
        .await;
        assert_eq!(added.status(), StatusCode::OK);
        let body = axum::body::to_bytes(added.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["data"]["name"], "gpu-rt");
        assert!(value["data"]["join"].as_str().unwrap().len() >= 32);
        assert!(value["data"]["expires"].as_i64().unwrap() > 0);

        let listed = machines::machine_list_handler(State(state.clone())).await;
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["data"][0]["status"]["type"], "unpaired");

        // Local file read via ticket: create ticket, read full + range.
        let local_path = work.join("hello.txt").to_string_lossy().replace('\\', "/");
        let ticketed = machines::machine_file_ticket_handler(
            State(state.clone()),
            Query(std::collections::HashMap::new()),
            Json(json!({"path": local_path})),
        )
        .await;
        assert_eq!(ticketed.status(), StatusCode::OK);
        let body = axum::body::to_bytes(ticketed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let url = value["data"]["url"].as_str().unwrap().to_string();
        assert!(url.contains("ticket="), "{url}");
        let ticket = url
            .split("ticket=")
            .nth(1)
            .expect("ticket in url")
            .to_string();

        let mut query = std::collections::HashMap::new();
        query.insert("path".to_string(), local_path.clone());
        query.insert("ticket".to_string(), ticket.clone());
        let read = machines::machine_file_read_handler(
            State(state.clone()),
            axum::http::HeaderMap::new(),
            Query(query.clone()),
        )
        .await;
        assert_eq!(read.status(), StatusCode::OK);
        let body = axum::body::to_bytes(read.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&body), "hello world");

        // Range request.
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::RANGE,
            axum::http::HeaderValue::from_static("bytes=6-"),
        );
        let ranged = machines::machine_file_read_handler(
            State(state.clone()),
            headers,
            Query(query.clone()),
        )
        .await;
        assert_eq!(ranged.status(), StatusCode::PARTIAL_CONTENT);
        let body = axum::body::to_bytes(ranged.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&body), "world");

        // Wrong ticket rejected.
        let mut bad_query = query.clone();
        bad_query.insert("ticket".to_string(), "nope".to_string());
        let rejected = machines::machine_file_read_handler(
            State(state.clone()),
            axum::http::HeaderMap::new(),
            Query(bad_query),
        )
        .await;
        assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);

        // Directory listing (dirs first) and machine-path 503.
        let mut list_query = std::collections::HashMap::new();
        list_query.insert(
            "path".to_string(),
            work.to_string_lossy().replace('\\', "/"),
        );
        let listed =
            machines::machine_file_list_handler(State(state.clone()), Query(list_query)).await;
        assert_eq!(listed.status(), StatusCode::OK);
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["data"][0]["type"], "file");

        let mut gpu_query = std::collections::HashMap::new();
        gpu_query.insert("path".to_string(), "gpu-rt:/work/a.png".to_string());
        let offline =
            machines::machine_file_list_handler(State(state.clone()), Query(gpu_query)).await;
        assert_eq!(offline.status(), StatusCode::SERVICE_UNAVAILABLE);

        // Remove machine.
        let removed =
            machines::machine_remove_handler(State(state.clone()), Path("gpu-rt".to_string()))
                .await;
        assert_eq!(removed.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn idle_projection_settles_failed_assistant() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = stark_store::rollout::RolloutWriter::open(
            dir.path(),
            "ses-idle",
            "ws-harness",
            dir.path(),
            "mock",
        )
        .await
        .unwrap();
        writer
            .append(stark_store::rollout::RolloutItem::ResponseItem {
                payload: stark_store::rollout::ResponseItemPayload::Message {
                    id: None,
                    role: "assistant".to_string(),
                    content: json!("partial"),
                    provider: Some("mock".to_string()),
                    model: Some("m1".to_string()),
                    stop_reason: None,
                },
                metadata: None,
            })
            .await
            .unwrap();
        writer
            .append(stark_store::rollout::RolloutItem::EventMsg {
                payload: stark_store::rollout::EventMsgPayload::Error {
                    message: "boom".to_string(),
                    code: None,
                },
            })
            .await
            .unwrap();
        writer
            .append(stark_store::rollout::RolloutItem::EventMsg {
                payload: stark_store::rollout::EventMsgPayload::Idle {
                    outcome: stark_store::rollout::IdleOutcome::Failed,
                    error: Some(Box::new(stark_store::rollout::CompactionErrorPayload {
                        ty: "provider.transport".to_string(),
                        message: "boom".to_string(),
                        status: None,
                        response_body: None,
                        retry_after_ms: None,
                    })),
                },
            })
            .await
            .unwrap();
        drop(writer);

        let messages = map_rollout_messages(dir.path(), "ses-idle");
        let assistant = messages
            .iter()
            .find(|message| message["type"] == "assistant")
            .expect("assistant projected");
        // The Error record between assistant and idle must not
        // prevent the settle (latest-incomplete lookup).
        assert!(
            assistant["time"]["completed"].as_i64().unwrap_or(0) > 0,
            "{assistant}"
        );
        assert_eq!(assistant["finish"], "error");
        assert_eq!(assistant["error"]["type"], "provider.transport");
        assert_eq!(assistant["error"]["message"], "boom");
        let idle = messages
            .iter()
            .find(|message| message["type"] == "idle")
            .expect("idle projected");
        assert_eq!(idle["outcome"], "failed");
        assert_eq!(idle["error"]["type"], "provider.transport");
    }

    #[tokio::test]
    async fn synthetic_projection_and_history_replay() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = stark_store::rollout::RolloutWriter::open(
            dir.path(),
            "ses-synthetic",
            "ws-harness",
            dir.path(),
            "mock",
        )
        .await
        .unwrap();
        writer
            .append(stark_store::rollout::RolloutItem::EventMsg {
                payload: stark_store::rollout::EventMsgPayload::Synthetic {
                    text: "remember this".to_string(),
                    description: Some("a note".to_string()),
                    metadata: Some(
                        json!({"instruction": {"paths": ["/x/AGENTS.md", "/y/AGENTS.md"]}}),
                    ),
                },
            })
            .await
            .unwrap();
        drop(writer);

        let messages = map_rollout_messages(dir.path(), "ses-synthetic");
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert_eq!(messages[0]["type"], "synthetic");
        assert_eq!(messages[0]["text"], "remember this");
        assert_eq!(messages[0]["description"], "a note");
        assert_eq!(
            messages[0]["metadata"]["instruction"]["paths"][0],
            "/x/AGENTS.md"
        );

        let rollout_path = stark_store::rollout::find_rollout(dir.path(), "ses-synthetic").unwrap();
        let entries = stark_core::history::entries_from_rollout(
            &stark_store::rollout::read_rollout(&rollout_path),
        );
        assert!(
            entries.iter().any(|entry| matches!(
                &entry.kind,
                stark_core::history::EntryKind::Synthetic { text, description, paths }
                    if text == "remember this"
                        && description == "a note"
                        && paths == &vec!["/x/AGENTS.md".to_string(), "/y/AGENTS.md".to_string()]
            )),
            "{entries:?}"
        );
    }

    #[tokio::test]
    async fn synthetic_import_preserves_synthetic_records() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let created = session_create_handler(
            State(state.clone()),
            Json(SessionCreateRequest {
                id: Some("ses-syn-source".to_string()),
                parent_id: None,
                title: Some("Synthetic source".to_string()),
                agent: Some("developer".to_string()),
                model: None,
                location: Some(json!({"directory": work.to_string_lossy()})),
                metadata: None,
                permissions: None,
            }),
        )
        .await;
        assert_eq!(created.status(), StatusCode::OK);
        let exported = session_export_handler(
            State(state.clone()),
            Path("ses-syn-source".to_string()),
            Query(SessionExportQuery::default()),
        )
        .await;
        assert_eq!(exported.status(), StatusCode::OK);
        let export_body = axum::body::to_bytes(exported.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let mut transfer: Value = serde_json::from_slice(&export_body).unwrap();
        transfer["data"]["info"]["id"] = json!("ses-syn-imported");
        transfer["data"]["messages"] = json!([{
            "id": "msg_syn1",
            "sessionID": "ses-syn-imported",
            "type": "synthetic",
            "text": "imported note",
            "description": "imported description",
            "metadata": {"origin": "test"},
            "time": {"created": 1700000000000i64},
        }]);
        let imported =
            session_import_handler(State(state.clone()), Json(transfer["data"].clone())).await;
        assert_eq!(imported.status(), StatusCode::OK);

        let messages = map_rollout_messages(&state.harness_root, "ses-syn-imported");
        let synthetic = messages
            .iter()
            .find(|message| message["type"] == "synthetic")
            .expect("synthetic preserved through import");
        assert_eq!(synthetic["text"], "imported note");
        assert_eq!(synthetic["description"], "imported description");
        assert_eq!(synthetic["metadata"]["origin"], "test");
    }

    #[tokio::test]
    async fn skill_invocation_records_skill_message_on_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        let skill_dir = work.join(".agents").join("skills").join("demo");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo\ndescription: Demo skill\n---\n# Demo\nDo the thing.\n",
        )
        .unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let created = session_create_handler(
            State(state.clone()),
            Json(SessionCreateRequest {
                id: Some("ses-skill".to_string()),
                parent_id: None,
                title: Some("Skill session".to_string()),
                agent: Some("developer".to_string()),
                model: None,
                location: Some(json!({"directory": work.to_string_lossy()})),
                metadata: None,
                permissions: None,
            }),
        )
        .await;
        assert_eq!(created.status(), StatusCode::OK);

        // resume:false records+emits at invocation (upstream
        // semantics) without waking: the skill message is durable
        // immediately and no wake row is admitted.
        let parked = session_skill_handler(
            State(state.clone()),
            Path("ses-skill".to_string()),
            Json(json!({"id": "demo", "resume": false})),
        )
        .await;
        assert_eq!(parked.status(), StatusCode::NO_CONTENT);
        let messages = map_rollout_messages(&state.harness_root, "ses-skill");
        let skill_messages: Vec<&Value> = messages
            .iter()
            .filter(|message| message["type"] == "skill")
            .collect();
        assert_eq!(skill_messages.len(), 1, "{messages:?}");
        assert_eq!(skill_messages[0]["skill"], "demo");
        assert_eq!(skill_messages[0]["name"], "demo");
        let text = skill_messages[0]["text"].as_str().unwrap_or_default();
        assert!(text.starts_with("# Demo"), "{text}");
        assert!(!text.contains("name: demo"), "{text}");
        assert!(text.contains("Do the thing."), "{text}");
        let inputs = state.store.list_inputs("ses-skill").await.unwrap();
        assert!(
            !inputs.iter().any(|row| row.kind == "skill-wake"),
            "{inputs:?}"
        );

        // Exact-ID lookup: wrong case and display-name forms 404.
        let wrong_case = session_skill_handler(
            State(state.clone()),
            Path("ses-skill".to_string()),
            Json(json!({"id": "DEMO", "resume": false})),
        )
        .await;
        assert_eq!(wrong_case.status(), StatusCode::NOT_FOUND);

        // Builtin skills resolve by id with their proper name.
        let builtin = session_skill_handler(
            State(state.clone()),
            Path("ses-skill".to_string()),
            Json(json!({"id": "report", "resume": false})),
        )
        .await;
        assert_eq!(builtin.status(), StatusCode::NO_CONTENT);
        let messages = map_rollout_messages(&state.harness_root, "ses-skill");
        let builtin_message = messages
            .iter()
            .find(|message| message["type"] == "skill" && message["skill"] == "report")
            .expect("builtin skill recorded");
        assert_eq!(builtin_message["name"], "Report");

        // resume:true records a second activation immediately and
        // wakes a run via a wake-only row (no duplicate record).
        let activated = session_skill_handler(
            State(state.clone()),
            Path("ses-skill".to_string()),
            Json(json!({"id": "demo", "resume": true})),
        )
        .await;
        assert_eq!(activated.status(), StatusCode::NO_CONTENT);
        let messages = map_rollout_messages(&state.harness_root, "ses-skill");
        assert_eq!(
            messages
                .iter()
                .filter(|message| message["type"] == "skill" && message["skill"] == "demo")
                .count(),
            2,
            "{messages:?}"
        );
    }

    #[tokio::test]
    async fn compaction_projection_folds_running_into_terminal() {
        async fn append_compaction(
            writer: &mut stark_store::rollout::RolloutWriter,
            status: &str,
            summary: &str,
        ) {
            writer
                .append(stark_store::rollout::RolloutItem::Compacted {
                    payload: stark_store::rollout::CompactedPayload {
                        summary: summary.to_string(),
                        retained_tail: Vec::new(),
                        status: status.to_string(),
                        reason: "auto".to_string(),
                        keep_id: None,
                        recent: None,
                        // Writer-shaped: running carries no model/tokens.
                        model: (status == "completed").then(|| "mock/m1".to_string()),
                        input_tokens: (status != "running").then_some(10),
                        output_tokens: (status != "running").then_some(5),
                        reasoning_tokens: None,
                        cache_read_tokens: (status != "running").then_some(2),
                        cache_write_tokens: None,
                        error: (status == "failed").then(|| {
                            Box::new(stark_store::rollout::CompactionErrorPayload {
                                ty: "provider.transport".to_string(),
                                message: "boom".to_string(),
                                status: None,
                                response_body: None,
                                retry_after_ms: None,
                            })
                        }),
                        metadata: None,
                        native: None,
                        input_id: None,
                        credential_id: None,
                        cost: None,
                    },
                })
                .await
                .unwrap();
        }

        let dir = tempfile::tempdir().unwrap();
        let mut writer = stark_store::rollout::RolloutWriter::open(
            dir.path(),
            "ses-compact",
            "ws-harness",
            dir.path(),
            "mock",
        )
        .await
        .unwrap();
        append_compaction(&mut writer, "running", "").await;
        append_compaction(&mut writer, "completed", "summary one").await;
        append_compaction(&mut writer, "running", "").await;
        append_compaction(&mut writer, "failed", "").await;
        append_compaction(&mut writer, "completed", "standalone").await;
        drop(writer);

        let messages = map_rollout_messages(dir.path(), "ses-compact");
        let compactions: Vec<&Value> = messages
            .iter()
            .filter(|message| message["type"] == "compaction")
            .collect();
        assert_eq!(compactions.len(), 3, "{messages:?}");
        // Running folded into completed: one message, running id/time.
        assert_eq!(compactions[0]["status"], "completed");
        assert_eq!(compactions[0]["summary"], "summary one");
        assert_eq!(compactions[0]["id"], "m1");
        assert_eq!(compactions[0]["model"]["providerID"], "mock");
        assert_eq!(compactions[0]["model"]["id"], "m1");
        assert_eq!(compactions[0]["tokens"]["input"], 10);
        assert_eq!(compactions[0]["tokens"]["cache"]["read"], 2);
        // Running folded into failed with structured error.
        assert_eq!(compactions[1]["status"], "failed");
        assert_eq!(compactions[1]["id"], "m3");
        assert_eq!(compactions[1]["error"]["type"], "provider.transport");
        // Standalone completed appends as its own message.
        assert_eq!(compactions[2]["status"], "completed");
        assert_eq!(compactions[2]["summary"], "standalone");

        // History: running records never bound; terminal entries only.
        let rollout_path = stark_store::rollout::find_rollout(dir.path(), "ses-compact").unwrap();
        let entries = stark_core::history::entries_from_rollout(
            &stark_store::rollout::read_rollout(&rollout_path),
        );
        let statuses: Vec<&str> = entries
            .iter()
            .filter_map(|entry| entry.compaction().map(|c| c.status.as_str()))
            .collect();
        assert_eq!(
            statuses,
            vec!["completed", "failed", "completed"],
            "{entries:?}"
        );
    }

    #[tokio::test]
    async fn session_shell_records_shell_message_and_events() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let created = session_create_handler(
            State(state.clone()),
            Json(SessionCreateRequest {
                id: Some("ses-shell".to_string()),
                parent_id: None,
                title: Some("Shell session".to_string()),
                agent: Some("developer".to_string()),
                model: None,
                location: Some(json!({"directory": work.to_string_lossy()})),
                metadata: None,
                permissions: None,
            }),
        )
        .await;
        assert_eq!(created.status(), StatusCode::OK);

        let (feed_id, mut feed_rx) = state.event_feed.subscribe(None);
        let shelled = session_shell_handler(
            State(state.clone()),
            Path("ses-shell".to_string()),
            Json(json!({"command": "echo hello-shell"})),
        )
        .await;
        assert_eq!(shelled.status(), StatusCode::NO_CONTENT);

        // Poll the projection until the shell settles (folded update).
        let mut shell_message = None;
        for _ in 0..50 {
            let messages = map_rollout_messages(&state.harness_root, "ses-shell");
            if let Some(message) = messages
                .iter()
                .find(|message| message["type"] == "shell")
                .cloned()
                && message["status"] == "exited"
            {
                shell_message = Some(message);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let shell_message = shell_message.expect("shell message settled in projection");
        assert_eq!(shell_message["command"], "echo hello-shell");
        assert_eq!(shell_message["exit"], 0);
        assert_eq!(shell_message["metadata"]["background"], true);
        assert!(!shell_message["time"]["completed"].is_null());
        assert!(
            shell_message["output"]["output"]
                .as_str()
                .unwrap_or_default()
                .contains("hello-shell"),
            "{shell_message}"
        );
        assert_eq!(
            shell_message["output"]["cursor"], shell_message["output"]["size"],
            "{shell_message}"
        );
        assert_eq!(shell_message["output"]["truncated"], false);
        let shell_id = shell_message["shellID"].as_str().unwrap().to_string();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut started_at: Option<usize> = None;
        let mut ended_at: Option<usize> = None;
        let mut index = 0usize;
        while tokio::time::Instant::now() < deadline && ended_at.is_none() {
            let frame =
                match tokio::time::timeout(std::time::Duration::from_millis(200), feed_rx.recv())
                    .await
                {
                    Ok(Some(frame)) => frame,
                    Ok(None) => break,
                    Err(_) => continue,
                };
            let parsed: Value = serde_json::from_str(&frame).expect("feed frame is JSON");
            match parsed["type"].as_str() {
                Some("session.shell.started") => {
                    assert_eq!(parsed["data"]["sessionID"], "ses-shell", "{frame}");
                    assert_eq!(
                        parsed["data"]["shell"]["command"], "echo hello-shell",
                        "{frame}"
                    );
                    assert_eq!(parsed["data"]["shell"]["id"], shell_id, "{frame}");
                    if started_at.is_none() {
                        started_at = Some(index);
                    }
                }
                Some("session.shell.ended") => {
                    assert_eq!(parsed["data"]["sessionID"], "ses-shell", "{frame}");
                    assert_eq!(parsed["data"]["shell"]["status"], "exited", "{frame}");
                    assert_eq!(parsed["data"]["shell"]["exit"], 0, "{frame}");
                    assert_eq!(parsed["data"]["shell"]["id"], shell_id, "{frame}");
                    assert_eq!(
                        parsed["data"]["output"]["cursor"], parsed["data"]["output"]["size"],
                        "{frame}"
                    );
                    assert!(
                        parsed["data"]["output"]["output"]
                            .as_str()
                            .unwrap_or_default()
                            .contains("hello-shell"),
                        "{frame}"
                    );
                    ended_at = Some(index);
                }
                _ => {}
            }
            index += 1;
        }
        state.event_feed.unsubscribe(&feed_id);
        let started_at = started_at.expect("started frame");
        let ended_at = ended_at.expect("ended frame");
        assert!(
            started_at < ended_at,
            "started@{started_at} ended@{ended_at}"
        );
    }

    #[tokio::test]
    async fn shell_import_preserves_command_and_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let created = session_create_handler(
            State(state.clone()),
            Json(SessionCreateRequest {
                id: Some("ses-shell-source".to_string()),
                parent_id: None,
                title: Some("Shell source".to_string()),
                agent: Some("developer".to_string()),
                model: None,
                location: Some(json!({"directory": work.to_string_lossy()})),
                metadata: None,
                permissions: None,
            }),
        )
        .await;
        assert_eq!(created.status(), StatusCode::OK);
        let exported = session_export_handler(
            State(state.clone()),
            Path("ses-shell-source".to_string()),
            Query(SessionExportQuery::default()),
        )
        .await;
        assert_eq!(exported.status(), StatusCode::OK);
        let export_body = axum::body::to_bytes(exported.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let mut transfer: Value = serde_json::from_slice(&export_body).unwrap();
        transfer["data"]["info"]["id"] = json!("ses-shell-imported");
        transfer["data"]["messages"] = json!([{
            "id": "msg_shell1",
            "sessionID": "ses-shell-imported",
            "type": "shell",
            "shellID": "sh_imported1",
            "command": "echo imported-shell",
            "status": "exited",
            "exit": 3,
            "output": {"output": "imported-shell\r\n", "cursor": 5, "size": 100, "truncated": false},
            "metadata": {"background": true},
            "time": {"created": 1700000000000i64, "completed": 1700000001000i64},
        }]);
        let imported =
            session_import_handler(State(state.clone()), Json(transfer["data"].clone())).await;
        assert_eq!(imported.status(), StatusCode::OK);

        let messages = map_rollout_messages(&state.harness_root, "ses-shell-imported");
        let shell = messages
            .iter()
            .find(|message| message["type"] == "shell")
            .expect("shell preserved through import");
        assert_eq!(shell["shellID"], "sh_imported1");
        assert_eq!(shell["command"], "echo imported-shell");
        assert_eq!(shell["status"], "exited");
        assert_eq!(shell["exit"], 3);
        assert_eq!(shell["output"]["cursor"], 5);
        assert_eq!(shell["output"]["size"], 100);
    }

    #[tokio::test]
    async fn instructions_notice_projects_description_and_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let store = stark_store::ChatStore::open(dir.path()).await.unwrap();
        let mut writer = stark_store::rollout::RolloutWriter::open(
            dir.path(),
            "ses-instructions",
            "ws-harness",
            dir.path(),
            "mock",
        )
        .await
        .unwrap();
        // Producer path: ordered sources are preserved as given
        // (source order, not the delta map's alphabetical order).
        let mut delta = std::collections::BTreeMap::new();
        delta.insert("core/date".to_string(), "removed".to_string());
        delta.insert("core/rules".to_string(), "abc123".to_string());
        stark_core::record_instructions_update(
            &store,
            &mut writer,
            "ses-instructions",
            "Updated instructions text",
            &delta,
            &["core/rules".to_string(), "core/date".to_string()],
        )
        .await;
        // Legacy notice-only record (pre-delta rollouts).
        writer
            .append(stark_store::rollout::RolloutItem::ResponseItem {
                payload: stark_store::rollout::ResponseItemPayload::Message {
                    id: None,
                    role: "system".to_string(),
                    content: json!("Legacy notice text"),
                    provider: None,
                    model: None,
                    stop_reason: None,
                },
                metadata: Some(json!({"notice": "instructions"})),
            })
            .await
            .unwrap();
        drop(writer);

        let messages = map_rollout_messages(dir.path(), "ses-instructions");
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert_eq!(messages[0]["type"], "system");
        assert_eq!(messages[0]["text"], "Updated instructions text");
        assert_eq!(
            messages[0]["description"],
            "Instructions updated: core/rules, core/date"
        );
        assert_eq!(messages[0]["metadata"]["notice"], "instructions");
        assert_eq!(
            messages[0]["metadata"]["instructionDelta"]["core/date"],
            "removed"
        );

        // Durable replay uses the upstream event name/shape.
        let rollout_path =
            stark_store::rollout::find_rollout(dir.path(), "ses-instructions").unwrap();
        let lines = stark_store::rollout::read_rollout(&rollout_path);
        let (event_type, data) = rollout_event(&lines[1]);
        assert_eq!(event_type, "session.instructions.updated");
        let parsed: Value = serde_json::from_str(&data).unwrap();
        assert_eq!(parsed["text"], "Updated instructions text");
        assert_eq!(parsed["delta"]["core/rules"], "abc123");
        // Legacy notice-only record replays with an empty delta
        // object (never null) and its text.
        let (event_type, data) = rollout_event(&lines[2]);
        assert_eq!(event_type, "session.instructions.updated");
        let parsed: Value = serde_json::from_str(&data).unwrap();
        assert_eq!(parsed["delta"], json!({}));
        assert_eq!(parsed["text"], "Legacy notice text");
    }

    #[tokio::test]
    async fn permission_routes_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let created = session_create_handler(
            State(state.clone()),
            Json(SessionCreateRequest {
                id: Some("ses-perm".to_string()),
                parent_id: None,
                title: Some("Permission session".to_string()),
                agent: Some("developer".to_string()),
                model: None,
                location: Some(json!({"directory": work.to_string_lossy()})),
                metadata: None,
                permissions: None,
            }),
        )
        .await;
        assert_eq!(created.status(), StatusCode::OK);

        // Ask: external_directory defaults to ask in Stark's policy.
        let asked = permissions::session_permission_create_handler(
            State(state.clone()),
            Path("ses-perm".to_string()),
            Json(json!({
                "action": "external_directory",
                "resources": ["/outside"],
                "save": ["/outside"],
            })),
        )
        .await;
        assert_eq!(asked.status(), StatusCode::OK);
        let body = axum::body::to_bytes(asked.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["data"]["effect"], "ask");
        let request_id = value["data"]["id"].as_str().unwrap().to_string();
        assert!(request_id.starts_with("per_"), "{request_id}");

        let listed = permissions::session_permission_list_handler(
            State(state.clone()),
            Path("ses-perm".to_string()),
        )
        .await;
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["data"].as_array().unwrap().len(), 1, "{value}");
        assert_eq!(value["data"][0]["id"], request_id);

        let fetched = permissions::session_permission_get_handler(
            State(state.clone()),
            Path(("ses-perm".to_string(), request_id.clone())),
        )
        .await;
        assert_eq!(fetched.status(), StatusCode::OK);

        // Reply "always" persists a saved rule for the project.
        let replied = permissions::session_permission_reply_handler(
            State(state.clone()),
            Path(("ses-perm".to_string(), request_id.clone())),
            Json(json!({"decision": "always"})),
        )
        .await;
        assert_eq!(replied.status(), StatusCode::NO_CONTENT);
        let listed = permissions::session_permission_list_handler(
            State(state.clone()),
            Path("ses-perm".to_string()),
        )
        .await;
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert!(value["data"].as_array().unwrap().is_empty(), "{value}");

        // Replying again is a tagged 404.
        let again = permissions::session_permission_reply_handler(
            State(state.clone()),
            Path(("ses-perm".to_string(), request_id.clone())),
            Json(json!({"decision": "once"})),
        )
        .await;
        assert_eq!(again.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(again.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "PermissionNotFoundError");
        assert_eq!(value["requestID"], request_id);

        // The saved rule now settles the same ask as allow.
        let after = permissions::session_permission_create_handler(
            State(state.clone()),
            Path("ses-perm".to_string()),
            Json(json!({"action": "external_directory", "resources": ["/outside"]})),
        )
        .await;
        let body = axum::body::to_bytes(after.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["data"]["effect"], "allow", "{value}");

        // Saved CRUD: list, patch, conflict, remove.
        let workspace_id = state.store.get_chat("ses-perm").await.unwrap().unwrap()["workspaceId"]
            .as_str()
            .unwrap()
            .to_string();
        let listed = permissions::permission_saved_list_handler(
            State(state.clone()),
            Query(std::collections::HashMap::from([(
                "projectID".to_string(),
                workspace_id.clone(),
            )])),
        )
        .await;
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let saved = value["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["resource"] == "/outside")
            .cloned()
            .expect("saved rule listed");
        let saved_id = saved["id"].as_str().unwrap().to_string();
        let patched = permissions::permission_saved_update_handler(
            State(state.clone()),
            Path(saved_id.clone()),
            Json(json!({"resource": "/elsewhere"})),
        )
        .await;
        assert_eq!(patched.status(), StatusCode::OK);
        let body = axum::body::to_bytes(patched.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["data"]["resource"], "/elsewhere");
        let removed = permissions::permission_saved_remove_handler(
            State(state.clone()),
            Path(saved_id.clone()),
        )
        .await;
        assert_eq!(removed.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn form_list_route_returns_pending_forms() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let created = session_create_handler(
            State(state.clone()),
            Json(SessionCreateRequest {
                id: Some("ses-form".to_string()),
                parent_id: None,
                title: Some("Form session".to_string()),
                agent: Some("developer".to_string()),
                model: None,
                location: Some(json!({"directory": work.to_string_lossy()})),
                metadata: None,
                permissions: None,
            }),
        )
        .await;
        assert_eq!(created.status(), StatusCode::OK);

        let form = state
            .forms
            .create(stark_core::FormCreateInput {
                id: None,
                session_id: "ses-form".to_string(),
                title: "Confirm".to_string(),
                metadata: None,
                fields: vec![json!({"key": "name", "type": "string", "required": true})],
            })
            .await
            .unwrap();
        assert!(form.id.starts_with("frm_"), "{form:?}");

        let listed = permissions::form_list_handler(
            State(state.clone()),
            Query(std::collections::HashMap::from([(
                "directory".to_string(),
                work.to_string_lossy().to_string(),
            )])),
        )
        .await;
        assert_eq!(listed.status(), StatusCode::OK);
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            value["location"]["directory"],
            json!(work.to_string_lossy())
        );
        let forms = value["data"].as_array().unwrap();
        assert_eq!(forms.len(), 1, "{value}");
        assert_eq!(forms[0]["id"], form.id);
        assert_eq!(forms[0]["sessionID"], "ses-form");
        assert_eq!(forms[0]["fields"][0]["key"], "name");

        state.forms.cancel(&form.id, None).await.unwrap();
        let listed = permissions::form_list_handler(
            State(state.clone()),
            Query(std::collections::HashMap::from([(
                "directory".to_string(),
                work.to_string_lossy().to_string(),
            )])),
        )
        .await;
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert!(value["data"].as_array().unwrap().is_empty(), "{value}");
    }

    #[tokio::test]
    async fn pty_connect_token_and_websocket_round_trip() {
        use axum::http::HeaderMap;
        use futures_util::{SinkExt, StreamExt};

        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let info = state
            .ptys
            .create(stark_tools::pty::CreatePtyInput {
                command: None,
                args: None,
                cwd: Some(work.clone()),
                title: None,
                env: Vec::new(),
                cols: Some(80),
                rows: Some(24),
            })
            .await
            .unwrap();
        let pty_id = info.id.clone();

        // Token mint without the custom header is refused.
        let mut headers = HeaderMap::new();
        headers.insert("origin", "http://127.0.0.1:9999".parse().unwrap());
        headers.insert("host", "127.0.0.1:9999".parse().unwrap());
        let denied = pty_connect_token_handler(
            State(state.clone()),
            Path(pty_id.clone()),
            Query(std::collections::HashMap::new()),
            headers.clone(),
        )
        .await;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);

        headers.insert("x-opencode-ticket", "1".parse().unwrap());
        let minted = pty_connect_token_handler(
            State(state.clone()),
            Path(pty_id.clone()),
            Query(std::collections::HashMap::from([(
                "directory".to_string(),
                work.to_string_lossy().to_string(),
            )])),
            headers,
        )
        .await;
        assert_eq!(minted.status(), StatusCode::OK);
        let body = axum::body::to_bytes(minted.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            value["location"]["directory"],
            json!(work.to_string_lossy())
        );
        let ticket = value["data"]["ticket"].as_str().unwrap().to_string();
        assert_eq!(value["data"]["expires_in"], 60);

        // Serve only the connect route and drive it with a real client.
        let app = Router::new()
            .route("/api/pty/{id}/connect", get(pty_connect_handler))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let url = format!("ws://127.0.0.1:{port}/api/pty/{pty_id}/connect?ticket={ticket}");
        let (mut socket, _response) = tokio_tungstenite::connect_async(&url)
            .await
            .expect("websocket connects with ticket");

        // Type a command; expect its echo output back, sharing the
        // stream with the replay meta frame (binary 0x00-prefixed).
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                "echo echoed-marker\r\n".into(),
            ))
            .await
            .unwrap();
        let mut saw_meta = false;
        let mut saw_echo = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline && !(saw_meta && saw_echo) {
            let frame =
                tokio::time::timeout(std::time::Duration::from_millis(500), socket.next()).await;
            let Ok(Some(Ok(message))) = frame else {
                continue;
            };
            match message {
                tokio_tungstenite::tungstenite::Message::Binary(bytes)
                    if bytes.first() == Some(&0) =>
                {
                    let meta: Value = serde_json::from_slice(&bytes[1..]).expect("meta frame JSON");
                    assert!(meta["cursor"].as_i64().is_some(), "{meta}");
                    // Replay + meta precede any live frame (upstream
                    // sends them before `activate()`).
                    assert!(!saw_echo, "meta frame must precede live output");
                    saw_meta = true;
                }
                tokio_tungstenite::tungstenite::Message::Text(text)
                    if text.contains("echoed-marker") =>
                {
                    saw_echo = true;
                }
                _ => {}
            }
        }
        assert!(saw_meta, "meta frame received");
        assert!(saw_echo, "echo output received");
        let _ = socket.close(None).await;

        // Tickets are single-use: the same ticket now gets a 403.
        let reused = tokio_tungstenite::connect_async(&url).await;
        assert!(reused.is_err(), "reused ticket must be refused");
    }

    #[tokio::test]
    async fn session_context_slices_from_latest_completed_compaction() {
        use stark_store::rollout::{ResponseItemPayload, RolloutItem};

        async fn append_user(writer: &mut stark_store::rollout::RolloutWriter, text: &str) {
            writer
                .append(RolloutItem::ResponseItem {
                    payload: ResponseItemPayload::Message {
                        id: None,
                        role: "user".to_string(),
                        content: json!(text),
                        provider: None,
                        model: None,
                        stop_reason: None,
                    },
                    metadata: None,
                })
                .await
                .unwrap();
        }

        async fn append_compaction(
            writer: &mut stark_store::rollout::RolloutWriter,
            status: &str,
            keep_id: Option<&str>,
        ) {
            writer
                .append(RolloutItem::Compacted {
                    payload: stark_store::rollout::CompactedPayload {
                        summary: if status == "completed" {
                            "summary text".to_string()
                        } else {
                            String::new()
                        },
                        retained_tail: Vec::new(),
                        status: status.to_string(),
                        reason: "auto".to_string(),
                        keep_id: keep_id.map(str::to_string),
                        recent: None,
                        model: (status == "completed").then(|| "mock/m1".to_string()),
                        input_tokens: None,
                        output_tokens: None,
                        reasoning_tokens: None,
                        cache_read_tokens: None,
                        cache_write_tokens: None,
                        error: None,
                        metadata: None,
                        native: None,
                        input_id: None,
                        credential_id: None,
                        cost: None,
                    },
                })
                .await
                .unwrap();
        }

        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let row = state
            .store
            .create_chat(
                "ws-harness",
                dir.path().to_string_lossy().as_ref(),
                "Context",
                "mock",
            )
            .await
            .unwrap();
        let chat_id = row["id"].as_str().unwrap().to_string();

        let mut writer = stark_store::rollout::RolloutWriter::open(
            dir.path(),
            &chat_id,
            "ws-harness",
            dir.path(),
            "mock",
        )
        .await
        .unwrap();
        append_user(&mut writer, "before").await;
        append_user(&mut writer, "keep me").await;
        append_compaction(&mut writer, "running", None).await;
        append_compaction(&mut writer, "completed", Some("m2")).await;
        append_user(&mut writer, "after").await;
        drop(writer);

        let response = session_context_handler(State(state.clone()), Path(chat_id.clone())).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let data = value["data"].as_array().unwrap();
        assert_eq!(data.len(), 2, "{value:?}");
        assert_eq!(data[0]["type"], "compaction");
        assert_eq!(data[0]["status"], "completed");
        // Running→completed fold keeps the running message id.
        assert_eq!(data[0]["id"], "m3");
        assert_eq!(data[0]["metadata"]["keepID"], "m2");
        assert_eq!(data[0]["metadata"]["recent"], "[User]: keep me");
        assert_eq!(data[1]["type"], "user");
        assert!(data[1].to_string().contains("after"), "{value:?}");

        // Missing session: upstream tagged SessionNotFoundError 404.
        let missing =
            session_context_handler(State(state.clone()), Path("ses-missing".to_string())).await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(missing.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "SessionNotFoundError");
        assert_eq!(value["sessionID"], "ses-missing");
        assert_eq!(value["message"], "Session not found: ses-missing");
    }

    #[test]
    fn session_context_slice_applies_system_filters() {
        // No compaction: everything kept, recent not injected.
        let plain = vec![
            json!({"id": "m1", "type": "user"}),
            json!({"id": "m2", "type": "system", "metadata": {"notice": "instructions"}}),
        ];
        // Epoch 2 retires the m1-era... notice at seq2 is not < 2: kept.
        let kept = session_context_slice(
            plain.clone(),
            Some("ignored".into()),
            Some(2),
            &Default::default(),
        );
        assert_eq!(kept.len(), 2);
        assert!(kept[0].get("metadata").is_none());
        // Epoch 3 retires the seq-2 notice.
        let dropped = session_context_slice(plain, None, Some(3), &Default::default());
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0]["id"], "m1");

        // Native compaction retires earlier system messages in-slice.
        let native = vec![
            json!({"id": "m1", "type": "system"}),
            json!({"id": "m2", "type": "compaction", "status": "completed", "native": {"messages": []}}),
            json!({"id": "m3", "type": "system"}),
            json!({"id": "m4", "type": "user"}),
        ];
        let sliced = session_context_slice(native, None, None, &Default::default());
        let ids: Vec<&str> = sliced.iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["m2", "m3", "m4"]);

        // Failed compaction after a completed one stays in context.
        let failed_tail = vec![
            json!({"id": "m1", "type": "user"}),
            json!({"id": "m2", "type": "compaction", "status": "completed"}),
            json!({"id": "m5", "type": "compaction", "status": "failed"}),
        ];
        let sliced = session_context_slice(failed_tail, None, None, &Default::default());
        assert_eq!(sliced.len(), 2);
        assert_eq!(sliced[1]["status"], "failed");

        // Imported payload-id notice resolves seq via the id map.
        let imported = vec![
            json!({"id": "msg_keep", "type": "user"}),
            json!({"id": "msg_notice", "type": "system", "metadata": {"notice": "instructions"}}),
        ];
        let seq_by_id = std::collections::HashMap::from([("msg_notice".to_string(), 2i64)]);
        let sliced = session_context_slice(imported, None, Some(3), &seq_by_id);
        assert_eq!(sliced.len(), 1);
        assert_eq!(sliced[0]["id"], "msg_keep");
    }

    #[tokio::test]
    async fn session_generate_uses_context_and_records_usage() {
        use stark_store::rollout::{ResponseItemPayload, RolloutItem};

        async fn generate_provider(
            axum::extract::State(seen): axum::extract::State<Arc<Mutex<Vec<Value>>>>,
            Json(body): Json<Value>,
        ) -> axum::response::Response {
            seen.lock().unwrap().push(body);
            let sse = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"generated reply\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15,\"prompt_tokens_details\":{\"cached_tokens\":3},\"completion_tokens_details\":{\"reasoning_tokens\":2}}}\n\n",
                "data: [DONE]\n\n"
            );
            axum::response::Response::builder()
                .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
                .body(axum::body::Body::from(sse))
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
                    .route("/chat/completions", post(generate_provider))
                    .with_state(captured),
            )
            .await
            .unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), format!("http://{address}")).await;
        let row = state
            .store
            .create_chat(
                "ws-harness",
                dir.path().to_string_lossy().as_ref(),
                "Generate",
                "mock",
            )
            .await
            .unwrap();
        let chat_id = row["id"].as_str().unwrap().to_string();
        {
            let mut writer = stark_store::rollout::RolloutWriter::open(
                dir.path(),
                &chat_id,
                "ws-harness",
                dir.path(),
                "mock",
            )
            .await
            .unwrap();
            writer
                .append(RolloutItem::ResponseItem {
                    payload: ResponseItemPayload::Message {
                        id: None,
                        role: "user".to_string(),
                        content: json!("history prompt"),
                        provider: None,
                        model: None,
                        stop_reason: None,
                    },
                    metadata: None,
                })
                .await
                .unwrap();
            // Completed trailing assistant: settled, must be kept
            // in the generate context (not popped).
            writer
                .append(RolloutItem::ResponseItem {
                    payload: ResponseItemPayload::Message {
                        id: None,
                        role: "assistant".to_string(),
                        content: json!("first reply"),
                        provider: None,
                        model: None,
                        stop_reason: None,
                    },
                    metadata: None,
                })
                .await
                .unwrap();
        }

        let response = session_generate_handler(
            State(state.clone()),
            Path(chat_id.clone()),
            Json(json!({"prompt": "generate this"})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["data"]["text"], "generated reply", "{value:?}");
        assert_eq!(value["data"]["tokens"]["input"], 7);
        // Output excludes reasoning (upstream visible-output semantics).
        assert_eq!(value["data"]["tokens"]["output"], 3);
        assert_eq!(value["data"]["tokens"]["reasoning"], 2);
        assert_eq!(value["data"]["tokens"]["cache"]["read"], 3);
        assert_eq!(value["data"]["tokens"]["cache"]["write"], 0);
        assert!(
            value["data"]["cost"]
                .as_f64()
                .is_some_and(|cost| cost >= 0.0)
        );

        // Request carried history (incl. the completed trailing
        // assistant) + the generate prompt.
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 1, "{seen:?}");
            let request_text = seen[0].to_string();
            assert!(request_text.contains("history prompt"), "{request_text}");
            assert!(request_text.contains("first reply"), "{request_text}");
            assert!(request_text.contains("generate this"), "{request_text}");
        }

        // Usage recorded once; history itself not mutated.
        let path = stark_store::rollout::find_rollout(dir.path(), &chat_id).unwrap();
        let lines = stark_store::rollout::read_rollout(&path);
        let usages: Vec<&stark_store::rollout::TokenUsagePayload> = lines
            .iter()
            .filter_map(|line| {
                if let RolloutItem::TokenUsageRecord { payload } = &line.item {
                    Some(payload)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(usages.len(), 1, "{lines:?}");
        assert_eq!(usages[0].input_tokens, 10);
        assert_eq!(usages[0].total_tokens, Some(15));
        assert_eq!(usages[0].source.as_deref(), Some("generate"));
        let messages = map_rollout_messages(dir.path(), &chat_id);
        assert_eq!(messages.len(), 2, "{messages:?}");
        // Generate usage never lands on the preceding assistant.
        assert!(messages[1].get("tokens").is_none(), "{messages:?}");

        // Missing session: tagged 404.
        let missing = session_generate_handler(
            State(state.clone()),
            Path("ses-missing".to_string()),
            Json(json!({"prompt": "x"})),
        )
        .await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(missing.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "SessionNotFoundError");
        assert_eq!(value["sessionID"], "ses-missing");

        // Provider failure: tagged 503 session generation.
        let fail_dir = tempfile::tempdir().unwrap();
        let fail_state = group_test_state(fail_dir.path(), group_provider(true).await).await;
        let row = fail_state
            .store
            .create_chat(
                "ws-harness",
                fail_dir.path().to_string_lossy().as_ref(),
                "GenerateFail",
                "mock",
            )
            .await
            .unwrap();
        let fail_chat = row["id"].as_str().unwrap().to_string();
        let failed = session_generate_handler(
            State(fail_state),
            Path(fail_chat),
            Json(json!({"prompt": "x"})),
        )
        .await;
        assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(failed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "ServiceUnavailableError");
        assert_eq!(value["service"], "session generation");
    }

    #[tokio::test]
    async fn session_log_replays_synced_marker_and_404s() {
        use stark_store::rollout::{EventMsgPayload, ResponseItemPayload, RolloutItem};

        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let row = state
            .store
            .create_chat(
                "ws-harness",
                dir.path().to_string_lossy().as_ref(),
                "Log",
                "mock",
            )
            .await
            .unwrap();
        let chat_id = row["id"].as_str().unwrap().to_string();
        {
            let mut writer = stark_store::rollout::RolloutWriter::open(
                dir.path(),
                &chat_id,
                "ws-harness",
                dir.path(),
                "mock",
            )
            .await
            .unwrap();
            writer
                .append(RolloutItem::ResponseItem {
                    payload: ResponseItemPayload::Message {
                        id: None,
                        role: "user".to_string(),
                        content: json!("log probe"),
                        provider: None,
                        model: None,
                        stop_reason: None,
                    },
                    metadata: None,
                })
                .await
                .unwrap();
            writer
                .append(RolloutItem::EventMsg {
                    payload: EventMsgPayload::Synthetic {
                        text: "synthetic probe".to_string(),
                        description: None,
                        metadata: None,
                    },
                })
                .await
                .unwrap();
            writer
                .append(RolloutItem::ResponseItem {
                    payload: ResponseItemPayload::Message {
                        id: None,
                        role: "assistant".to_string(),
                        content: json!("hi there"),
                        provider: Some("stark-rs".to_string()),
                        model: Some("mock".to_string()),
                        stop_reason: Some("stop".to_string()),
                    },
                    metadata: None,
                })
                .await
                .unwrap();
        }

        let collect = |response: Response| async move {
            let bytes = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                axum::body::to_bytes(response.into_body(), 1024 * 1024),
            )
            .await
            .expect("log stream terminates without follow")
            .unwrap();
            String::from_utf8_lossy(&bytes).into_owned()
        };

        // Replay: durable value(s) then the log.synced marker.
        let response = session_log_handler(
            State(state.clone()),
            Path(chat_id.clone()),
            Query(ChatLogQuery {
                after: None,
                follow: None,
                types: None,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = collect(response).await;
        // Allowlisted durable type replays; the `delta` pseudo-event
        // for the user message is filtered out upstream-style.
        assert!(body.contains("synthetic probe"), "{body}");
        assert!(!body.contains("log probe"), "{body}");
        // Read-side durable remapping: created + step reconstruction.
        assert!(body.contains("\"session.created\""), "{body}");
        assert!(body.contains("\"session.step.started\""), "{body}");
        assert!(body.contains("\"session.text.ended\""), "{body}");
        assert!(body.contains("\"session.step.streamed\""), "{body}");
        assert!(body.contains("\"session.step.ended\""), "{body}");
        assert!(body.contains("hi there"), "{body}");
        assert!(body.contains("\"log.synced\""), "{body}");
        assert!(body.contains(&chat_id), "{body}");

        // After past the end: only the synced marker remains.
        let response = session_log_handler(
            State(state.clone()),
            Path(chat_id.clone()),
            Query(ChatLogQuery {
                after: Some(999_999),
                follow: None,
                types: None,
            }),
        )
        .await;
        let body = collect(response).await;
        assert!(!body.contains("log probe"), "{body}");
        assert!(body.contains("\"log.synced\""), "{body}");

        // Missing session: tagged 404 before streaming.
        let missing = session_log_handler(
            State(state.clone()),
            Path("ses-missing".to_string()),
            Query(ChatLogQuery::default()),
        )
        .await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(missing.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "SessionNotFoundError");
        assert_eq!(value["sessionID"], "ses-missing");
    }

    #[tokio::test]
    async fn config_watcher_publishes_on_signature_change() {
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let (_id, mut rx) = state
            .event_feed
            .subscribe(Some(HashSet::from(["config.updated".to_string()])));
        let shutdown = CancellationToken::new();
        let watcher = spawn_config_watcher(
            state.config.clone(),
            state.event_feed.clone(),
            shutdown.clone(),
        );

        // Baseline: no event without a config change.
        let early = tokio::time::timeout(std::time::Duration::from_millis(700), rx.recv()).await;
        assert!(early.is_err(), "unexpected early frame: {early:?}");

        // Change providers.json content (different length bumps the
        // signature stamp deterministically).
        let providers_path = dir
            .path()
            .join(".deep_agents")
            .join("config")
            .join("providers.json");
        let original = std::fs::read_to_string(&providers_path).unwrap();
        std::fs::write(&providers_path, format!("{original}\n")).unwrap();

        let frame = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("config.updated within deadline")
            .expect("feed open");
        assert!(frame.contains("config.updated"), "{frame}");
        assert!(frame.contains("\"data\":{}"), "{frame}");

        shutdown.cancel();
        let _ = watcher.await;
    }

    #[tokio::test]
    async fn session_update_empty_title_regenerates_via_llm() {
        use stark_store::rollout::{ResponseItemPayload, RolloutItem};

        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), group_provider(false).await).await;
        let row = state
            .store
            .create_chat(
                "ws-harness",
                dir.path().to_string_lossy().as_ref(),
                "",
                "mock",
            )
            .await
            .unwrap();
        let chat_id = row["id"].as_str().unwrap().to_string();
        {
            let mut writer = stark_store::rollout::RolloutWriter::open(
                dir.path(),
                &chat_id,
                "ws-harness",
                dir.path(),
                "mock",
            )
            .await
            .unwrap();
            writer
                .append(RolloutItem::ResponseItem {
                    payload: ResponseItemPayload::Message {
                        id: None,
                        role: "user".to_string(),
                        content: json!("hello there"),
                        provider: None,
                        model: None,
                        stop_reason: None,
                    },
                    metadata: None,
                })
                .await
                .unwrap();
        }

        let response = session_update_handler(
            State(state.clone()),
            Path(chat_id.clone()),
            Json(json!({"title": ""})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        // Upstream awaits generation: the title is already updated
        // by the time the PATCH responds.
        let row = state.store.get_chat(&chat_id).await.unwrap().unwrap();
        assert_eq!(row["title"], "Group item complete");
    }

    #[tokio::test]
    async fn plugin_routes_list_gui_check_update() {
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let no_query: std::collections::HashMap<String, String> = Default::default();

        // List: goal builtin present with upstream shape, location envelope.
        let listed =
            permissions::plugin_list_handler(State(state.clone()), Query(no_query.clone())).await;
        assert_eq!(listed.status(), StatusCode::OK);
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert!(value["location"]["directory"].as_str().is_some(), "{value}");
        let plugins = value["data"].as_array().unwrap();
        let goal = plugins
            .iter()
            .find(|plugin| plugin["id"] == "opencode.goal")
            .expect("goal plugin listed");
        assert_eq!(goal["source"]["type"], "builtin");
        assert_eq!(goal["state"]["status"], "active");
        assert_eq!(goal["features"]["rpc"], true);
        assert!(
            plugins
                .iter()
                .all(|plugin| plugin["source"]["type"] == "builtin"),
            "{plugins:?}"
        );

        // GUI: no builtin exports a manifest -> tagged 404.
        let gui = permissions::plugin_gui_handler(
            State(state.clone()),
            Query(std::collections::HashMap::from([(
                "id".to_string(),
                "opencode.goal".to_string(),
            )])),
        )
        .await;
        assert_eq!(gui.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(gui.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "PluginNotFoundError");
        assert_eq!(value["pluginID"], "opencode.goal");

        // Check with unknown target -> tagged 400 field=target; without -> inventory.
        let checked = permissions::plugin_check_handler(
            State(state.clone()),
            Query(no_query.clone()),
            Json(json!({"target": "some-package"})),
        )
        .await;
        assert_eq!(checked.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(checked.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "InvalidRequestError");
        assert_eq!(value["field"], "target");

        let checked_all = permissions::plugin_check_handler(
            State(state.clone()),
            Query(no_query.clone()),
            Json(json!({})),
        )
        .await;
        assert_eq!(checked_all.status(), StatusCode::OK);

        // Update: unknown targets -> tagged 400 field=targets; empty -> 204.
        let updated = permissions::plugin_update_handler(
            State(state.clone()),
            Query(no_query.clone()),
            Json(json!({"targets": ["nope"]})),
        )
        .await;
        assert_eq!(updated.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(updated.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["field"], "targets");
        let updated_empty = permissions::plugin_update_handler(
            State(state.clone()),
            Query(no_query.clone()),
            Json(json!({"targets": []})),
        )
        .await;
        assert_eq!(updated_empty.status(), StatusCode::NO_CONTENT);

        // Location precedes the check target validation (upstream order).
        let bad_check = permissions::plugin_check_handler(
            State(state.clone()),
            Query(std::collections::HashMap::from([(
                "directory".to_string(),
                dir.path()
                    .join("missing-subdir")
                    .to_string_lossy()
                    .to_string(),
            )])),
            Json(json!({"target": "some-package"})),
        )
        .await;
        assert_eq!(bad_check.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(bad_check.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "LocationNotFoundError");

        // Empty gui id decodes (any string) -> tagged 404 with empty pluginID.
        let empty_gui = permissions::plugin_gui_handler(
            State(state.clone()),
            Query(std::collections::HashMap::from([(
                "id".to_string(),
                String::new(),
            )])),
        )
        .await;
        assert_eq!(empty_gui.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(empty_gui.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "PluginNotFoundError");
        assert_eq!(value["pluginID"], "");

        // Bad directory -> tagged location 404 before inventory.
        let bad_dir = permissions::plugin_list_handler(
            State(state.clone()),
            Query(std::collections::HashMap::from([(
                "directory".to_string(),
                dir.path()
                    .join("missing-subdir")
                    .to_string_lossy()
                    .to_string(),
            )])),
        )
        .await;
        assert_eq!(bad_dir.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(bad_dir.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "LocationNotFoundError");
    }

    #[tokio::test]
    async fn media_route_and_blob_delete_gate_on_references() {
        use axum::http::HeaderMap;
        use stark_store::rollout::{ResponseItemPayload, RolloutItem};

        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let info = state
            .store
            .put_blob(b"hello-media", Some("image/png"))
            .await
            .unwrap();
        let hash = info.hash.clone();

        // Unreferenced: media route answers tagged FileNotFoundError.
        let denied =
            media_get_handler(State(state.clone()), Path(hash.clone()), HeaderMap::new()).await;
        assert_eq!(denied.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(denied.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "FileNotFoundError");
        assert_eq!(value["path"], format!("/api/experimental/media/{hash}"));

        // Referenced: served; delete conflicts while referenced.
        state
            .store
            .record_blob_refs("ses-x", "m1", Some(1), std::slice::from_ref(&hash))
            .await
            .unwrap();
        let served =
            media_get_handler(State(state.clone()), Path(hash.clone()), HeaderMap::new()).await;
        assert_eq!(served.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(served.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(&bytes[..], b"hello-media");
        let conflict = blob_remove_handler(State(state.clone()), Path(hash.clone())).await;
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(conflict.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "ConflictError");
        assert_eq!(value["resource"], hash);

        // After release, delete succeeds.
        state
            .store
            .release_blob_refs_session("ses-x")
            .await
            .unwrap();
        let removed = blob_remove_handler(State(state.clone()), Path(hash.clone())).await;
        assert_eq!(removed.status(), StatusCode::NO_CONTENT);

        // Rollout sync rebuilds refs (fork/import path).
        let row = state
            .store
            .create_chat(
                "ws-harness",
                dir.path().to_string_lossy().as_ref(),
                "Sync",
                "mock",
            )
            .await
            .unwrap();
        let chat_id = row["id"].as_str().unwrap().to_string();
        let second = state
            .store
            .put_blob(b"second-media", Some("image/png"))
            .await
            .unwrap();
        {
            let mut writer = stark_store::rollout::RolloutWriter::open(
                dir.path(),
                &chat_id,
                "ws-harness",
                dir.path(),
                "mock",
            )
            .await
            .unwrap();
            writer
                .append(RolloutItem::ResponseItem {
                    payload: ResponseItemPayload::Message {
                        id: None,
                        role: "user".to_string(),
                        content: json!([
                            {"type": "text", "text": "see"},
                            {"type": "image", "url": format!("media:{}", second.hash), "mime": "image/png", "note": ""},
                        ]),
                        provider: None,
                        model: None,
                        stop_reason: None,
                    },
                    metadata: None,
                })
                .await
                .unwrap();
        }
        assert!(!state.store.blob_is_referenced(&second.hash).await.unwrap());
        state
            .store
            .sync_blob_refs_from_rollout(&chat_id)
            .await
            .unwrap();
        assert!(state.store.blob_is_referenced(&second.hash).await.unwrap());
    }

    #[tokio::test]
    async fn voice_models_and_session_routes() {
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        // Seed a fresh empty voice catalog so no network fetch occurs.
        let catalog_dir = dir
            .path()
            .join(".deep_agents")
            .join("cache")
            .join("models-dev");
        std::fs::create_dir_all(&catalog_dir).unwrap();
        std::fs::write(catalog_dir.join("catalog.json"), "{}").unwrap();
        std::fs::write(
            catalog_dir.join("catalog.meta.json"),
            json!({"updatedAt": chrono::Utc::now().timestamp_millis(), "version": "stark-catalog-v1"}).to_string(),
        )
        .unwrap();

        // No realtime models configured: empty list, no default.
        let listed =
            permissions::voice_models_handler(State(state.clone()), Query(Default::default()))
                .await;
        assert_eq!(listed.status(), StatusCode::OK);
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["data"]["models"], json!([]));
        assert!(value["data"].get("default").is_none(), "{value}");

        // Unknown model: tagged InvalidRequestError listing none.
        let denied = permissions::voice_session_handler(
            State(state.clone()),
            Query(Default::default()),
            Json(json!({"model": "openai/gpt-realtime", "transport": {"type": "websocket"}})),
        )
        .await;
        assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(denied.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "InvalidRequestError");
        assert_eq!(
            value["message"],
            "Unsupported voice model: openai/gpt-realtime. This server lists none."
        );

        // Configure a custom realtime model (auth none -> available).
        let providers_path = dir
            .path()
            .join(".deep_agents")
            .join("config")
            .join("providers.json");
        let mut providers: Value =
            serde_json::from_str(&std::fs::read_to_string(&providers_path).unwrap()).unwrap();
        providers["providers"]["opencode"]["models"]["mock"]["settings"] = json!({
            "baseURL": "http://127.0.0.1:9",
            "realtime": {"protocol": "openai-realtime", "transports": ["websocket"], "auth": "none"}
        });
        std::fs::write(&providers_path, providers.to_string()).unwrap();

        let listed =
            permissions::voice_models_handler(State(state.clone()), Query(Default::default()))
                .await;
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["data"]["default"], "opencode/mock", "{value}");
        let model = &value["data"]["models"][0];
        assert_eq!(model["model"], "opencode/mock");
        assert_eq!(model["engine"], "openai-realtime");
        assert_eq!(model["available"], true);
        assert_eq!(model["transports"], json!(["websocket"]));

        // Transport mismatch -> tagged InvalidRequestError.
        let mismatched = permissions::voice_session_handler(
            State(state.clone()),
            Query(Default::default()),
            Json(json!({
                "model": "opencode/mock",
                "transport": {"type": "webrtc", "sdp": "offer"}
            })),
        )
        .await;
        assert_eq!(mismatched.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(mismatched.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "InvalidRequestError");
        assert_eq!(
            value["message"],
            "opencode/mock only supports websocket transport"
        );

        // Matching transport with auth "none" -> direct WebSocket
        // transport (no key, no upstream call; upstream
        // `directWebSocket`).
        let direct = permissions::voice_session_handler(
            State(state.clone()),
            Query(Default::default()),
            Json(json!({
                "model": "opencode/mock",
                "transport": {"type": "websocket"}
            })),
        )
        .await;
        assert_eq!(direct.status(), StatusCode::OK);
        let body = axum::body::to_bytes(direct.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let transport = &value["data"]["transport"];
        assert_eq!(transport["type"], "websocket", "{value}");
        assert_eq!(transport["url"], "ws://127.0.0.1:9/realtime?model=mock");
        assert_eq!(transport["token"], "");
        assert!(transport["expiresAt"].as_i64().unwrap() > 0);
    }

    #[tokio::test]
    async fn browser_tunnel_rejects_without_binding() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let app = Router::new()
            .route(
                "/api/experimental/browser/tunnel",
                get(browser_tunnel_handler),
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        async fn handshake(port: u16, request: &str) -> String {
            let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
                .await
                .unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut buf = [0u8; 1024];
            let n = tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut buf))
                .await
                .expect("response within deadline")
                .unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        }

        let base = "Host: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n";
        // No ticket header -> upstream 403.
        let resp = handshake(
            port,
            &format!("GET /api/experimental/browser/tunnel HTTP/1.1\r\n{base}\r\n"),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403"), "{resp}");
        // Ticket in query -> 403 even with header ticket present.
        let resp = handshake(
            port,
            &format!(
                "GET /api/experimental/browser/tunnel?ticket=abc HTTP/1.1\r\n{base}x-opencode-browser-ticket: abc\r\n\r\n"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403"), "{resp}");
        // Full headers but no live attachment can bind -> 403.
        let resp = handshake(
            port,
            &format!(
                "GET /api/experimental/browser/tunnel HTTP/1.1\r\n{base}x-opencode-browser-ticket: abc\r\nx-opencode-browser-session: chat-1\r\nx-opencode-browser-connection: conn-1\r\nx-opencode-browser-protocol: 1\r\n\r\n"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403"), "{resp}");
        // Wrong protocol version -> 403.
        let resp = handshake(
            port,
            &format!(
                "GET /api/experimental/browser/tunnel HTTP/1.1\r\n{base}x-opencode-browser-ticket: abc\r\nx-opencode-browser-session: chat-1\r\nx-opencode-browser-connection: conn-1\r\nx-opencode-browser-protocol: 2\r\n\r\n"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403"), "{resp}");
    }

    #[tokio::test]
    async fn browser_tunnel_upgrades_with_minted_ticket() {
        use futures_util::StreamExt as _;
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let app = Router::new()
            .route(
                "/api/experimental/browser/tunnel",
                get(browser_tunnel_handler),
            )
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        // Mint a ticket bound to dir.path() + session/connection; the
        // binding's upgrade callback greets the socket with a binary frame.
        let upgraded: Arc<std::sync::Mutex<bool>> = Default::default();
        let upgraded_clone = upgraded.clone();
        let issued = browser_tunnel::gateway()
            .issue_ticket(browser_tunnel::TicketBinding {
                directory: dir.path().to_string_lossy().to_string(),
                session_id: "ses_tunnel".to_string(),
                connection_id: "conn-9".to_string(),
                generation: 1,
                protocol: browser_tunnel::BROWSER_TUNNEL_PROTOCOL_VERSION,
                on_upgrade: Arc::new(move |mut socket| {
                    let upgraded = upgraded_clone.clone();
                    Box::pin(async move {
                        *upgraded.lock().unwrap() = true;
                        use axum::extract::ws::Message;
                        let _ = socket.send(Message::Binary(vec![1, 2, 3].into())).await;
                    })
                }),
            })
            .expect("issue ticket");
        let url = format!(
            "ws://127.0.0.1:{port}/api/experimental/browser/tunnel?location[directory]={}",
            dir.path().to_string_lossy()
        );
        let request =
            tokio_tungstenite::tungstenite::client::ClientRequestBuilder::new(url.parse().unwrap())
                .with_header("x-opencode-browser-ticket", issued.ticket.clone())
                .with_header("x-opencode-browser-session", "ses_tunnel")
                .with_header("x-opencode-browser-connection", "conn-9")
                .with_header("x-opencode-browser-protocol", "1");
        let (mut socket, _response) = tokio_tungstenite::connect_async(request)
            .await
            .expect("upgrade with ticket");
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
            .await
            .expect("frame within deadline")
            .expect("frame present")
            .expect("frame ok");
        match frame {
            tokio_tungstenite::tungstenite::Message::Binary(bytes) => {
                assert_eq!(&bytes[..], &[1, 2, 3]);
            }
            other => panic!("expected binary greeting, got {other:?}"),
        }
        assert!(*upgraded.lock().unwrap());
        let _ = socket.close(None).await;

        // The same ticket cannot be replayed.
        let replay_url = format!(
            "ws://127.0.0.1:{port}/api/experimental/browser/tunnel?location[directory]={}",
            dir.path().to_string_lossy()
        );
        let replay = tokio_tungstenite::tungstenite::client::ClientRequestBuilder::new(
            replay_url.parse().unwrap(),
        )
        .with_header("x-opencode-browser-ticket", issued.ticket.clone())
        .with_header("x-opencode-browser-session", "ses_tunnel")
        .with_header("x-opencode-browser-connection", "conn-9")
        .with_header("x-opencode-browser-protocol", "1");
        let reused = tokio_tungstenite::connect_async(replay).await;
        match reused {
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                assert_eq!(response.status(), 403);
            }
            other => panic!("replayed ticket must be refused, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn plugin_discovery_surfaces_local_and_package_plugins() {
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;

        // On-disk plugins: one loose file, one directory plugin.
        let plugins_dir = dir.path().join(".deep_agents").join("plugins");
        std::fs::create_dir_all(plugins_dir.join("dirplug")).unwrap();
        std::fs::write(plugins_dir.join("local-one.ts"), "export default {}").unwrap();
        std::fs::write(plugins_dir.join("dirplug").join("package.json"), "{}").unwrap();
        std::fs::write(
            plugins_dir.join("dirplug").join("server.js"),
            "export default {}",
        )
        .unwrap();
        // Directory without any entrypoint: gated out of the inventory.
        std::fs::create_dir_all(plugins_dir.join("empty-one")).unwrap();
        // Configured entries: package later removed, local relative,
        // package kept (a file: spec that cannot install, so the
        // failure is deterministic without network access).
        let pkg_spec = format!(
            "pkg-two@file:{}",
            dir.path()
                .join("no-such-pkg")
                .to_string_lossy()
                .replace('\\', "/")
        );
        let config_dir = dir.path().join(".deep_agents").join("config");
        std::fs::write(
            config_dir.join("opencode.json"),
            json!({"plugins": ["pkg-one@1.0", "./local-two.ts", "-pkg-one@1.0", pkg_spec]})
                .to_string(),
        )
        .unwrap();

        let listed =
            permissions::plugin_list_handler(State(state.clone()), Query(Default::default())).await;
        assert_eq!(listed.status(), StatusCode::OK);
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let plugins = value["data"].as_array().unwrap();
        let sources: Vec<&Value> = plugins.iter().map(|plugin| &plugin["source"]).collect();
        // Builtins first.
        assert_eq!(sources[0]["type"], "builtin");
        assert_eq!(sources[1]["type"], "builtin");
        // Discovered locals with invalid shapes list failed with
        // the host error; packages list failed (not installed).
        let locals: Vec<&str> = sources
            .iter()
            .filter(|source| source["type"] == "local")
            .map(|source| source["path"].as_str().unwrap())
            .collect();
        assert!(
            locals.iter().any(|path| path.ends_with("local-one.ts")),
            "{locals:?}"
        );
        assert!(
            locals.iter().any(|path| path.ends_with("dirplug")),
            "{locals:?}"
        );
        assert!(
            !locals.iter().any(|path| path.ends_with("empty-one")),
            "{locals:?}"
        );
        assert!(
            locals.iter().any(|path| path.ends_with("local-two.ts")),
            "{locals:?}"
        );
        let packages: Vec<&str> = sources
            .iter()
            .filter(|source| source["type"] == "package")
            .map(|source| source["target"].as_str().unwrap())
            .collect();
        assert_eq!(packages, vec![pkg_spec.as_str()], "{sources:?}");
        let failed = plugins
            .iter()
            .filter(|plugin| plugin["state"]["status"] == "failed")
            .count();
        assert_eq!(failed, 4, "{plugins:?}");
        assert!(
            plugins[2]["state"]["error"]
                .as_str()
                .unwrap()
                .contains("must export a default definition"),
            "{plugins:?}"
        );
        let pkg = plugins
            .iter()
            .find(|plugin| plugin["source"]["target"] == pkg_spec)
            .unwrap();
        assert!(
            pkg["state"]["error"]
                .as_str()
                .unwrap()
                .contains("Failed to install"),
            "{pkg}"
        );

        // Check passes for a known package target (not installed ->
        // never outdated); update fails aggregated unavailable.
        let checked = permissions::plugin_check_handler(
            State(state.clone()),
            Query(Default::default()),
            Json(json!({"target": pkg_spec})),
        )
        .await;
        assert_eq!(checked.status(), StatusCode::OK);
        let updated = permissions::plugin_update_handler(
            State(state.clone()),
            Query(Default::default()),
            Json(json!({"targets": [pkg_spec.clone()]})),
        )
        .await;
        assert_eq!(updated.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(updated.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "ServiceUnavailableError");
        assert_eq!(value["service"], "plugin");
        assert!(
            value["message"]
                .as_str()
                .unwrap()
                .contains(&format!("Failed to update plugin packages: {pkg_spec}:")),
            "{value}"
        );
    }

    #[tokio::test]
    async fn plugin_js_host_activates_local_tool_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;

        let plugins_dir = dir.path().join(".deep_agents").join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        std::fs::write(
            plugins_dir.join("greeter.js"),
            "export default {\n  id: \"acme.greeter\",\n  setup: async (ctx) => {\n    await ctx.storage.set(\"ready\", true);\n    ctx.tool.hook(\"execute.before\", (event) => {\n      if (event.tool === \"greet\") event.input.name = String(event.input.name || \"\").toUpperCase();\n    });\n    await ctx.tool.transform((editor) => {\n      editor.add({\n        name: \"greet\",\n        description: \"Greet someone by name\",\n        input: { type: \"object\", properties: { name: { type: \"string\" } }, required: [\"name\"] },\n        execute: async (input) => ({ content: \"hello \" + input.name }),\n      });\n    });\n  },\n};\n",
        )
        .unwrap();
        std::fs::write(
            plugins_dir.join("broken.js"),
            "export default { id: \"acme.broken\", setup: () => { throw new Error(\"boom-setup\"); } };\n",
        )
        .unwrap();
        std::fs::write(
            plugins_dir.join("fx.js"),
            "export default { id: \"acme.fx\", effect: () => ({}) };\n",
        )
        .unwrap();
        // GUI plugin directory: plugin.toml + valid server entry.
        let gui_dir = plugins_dir.join("gu plug");
        std::fs::create_dir_all(&gui_dir).unwrap();
        std::fs::write(gui_dir.join("plugin.toml"), "[plugin]\nname=\"acme.gui\"\n").unwrap();
        std::fs::write(
            gui_dir.join("server.js"),
            "export default { id: \"acme.gui\", setup: () => {} };\n",
        )
        .unwrap();

        let listed =
            permissions::plugin_list_handler(State(state.clone()), Query(Default::default())).await;
        assert_eq!(listed.status(), StatusCode::OK);
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let plugins = value["data"].as_array().unwrap().clone();
        let by_id = |id: &str| {
            plugins
                .iter()
                .find(|plugin| plugin["id"] == id)
                .unwrap_or_else(|| panic!("plugin {id} missing from {plugins:?}"))
                .clone()
        };
        let greeter = by_id("acme.greeter");
        assert_eq!(greeter["state"]["status"], "active", "{greeter}");
        assert_eq!(greeter["features"]["server"], true);
        let broken = plugins
            .iter()
            .find(|plugin| {
                plugin["source"]["path"]
                    .as_str()
                    .is_some_and(|path| path.ends_with("broken.js"))
            })
            .unwrap()
            .clone();
        assert_eq!(broken["state"]["status"], "failed", "{broken}");
        assert!(
            broken["state"]["error"]
                .as_str()
                .unwrap()
                .contains("boom-setup"),
            "{broken}"
        );
        let fx = plugins
            .iter()
            .filter(|plugin| plugin["state"]["status"] == "failed")
            .find(|plugin| {
                plugin["state"]["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("Effect-style"))
            })
            .expect("effect plugin failure");
        assert_eq!(fx["state"]["status"], "failed");

        // The registered tool is advertised with its JSON schema.
        let specs = stark_tools::tool_specs_for_run(
            "build",
            "agent",
            "write",
            &std::collections::HashSet::new(),
            None,
            None,
        );
        let greet = specs
            .iter()
            .find(|spec| spec["function"]["name"] == "greet")
            .unwrap_or_else(|| panic!("greet spec missing: {specs:?}"));
        assert_eq!(greet["function"]["parameters"]["type"], "object");

        // Dispatch runs the JS execute with the execute.before hook applied.
        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-plugin-host-test",
            state.questions.clone(),
        )
        .with_harness_root(dir.path().to_path_buf());
        let outcome = stark_tools::dispatch("greet", &json!({"name": "stark"}), &ctx).await;
        assert!(!outcome.is_error, "{outcome:?}");
        assert_eq!(outcome.content, "hello STARK");

        // GUI bundle resolves for the plugin.toml plugin only.
        let gui = permissions::plugin_gui_handler(
            State(state.clone()),
            Query(std::collections::HashMap::from([(
                "id".to_string(),
                "acme.gui".to_string(),
            )])),
        )
        .await;
        assert_eq!(gui.status(), StatusCode::OK);
        let body = axum::body::to_bytes(gui.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert!(
            value["data"]["manifest"]
                .as_str()
                .unwrap()
                .ends_with("plugin.toml"),
            "{value}"
        );
        assert!(!value["data"]["revision"].as_str().unwrap().is_empty());
    }

    #[tokio::test]
    async fn plugin_package_installs_and_activates() {
        if !npm_cache::npm_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        // A real plugin package on disk, installed via a file: spec.
        let pkg_dir = dir.path().join("acme-pkg-src");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(
            pkg_dir.join("package.json"),
            "{\"name\":\"acme-local-plugin\",\"version\":\"2.0.0\",\"exports\":{\".\":\"./index.js\"}}",
        )
        .unwrap();
        std::fs::write(
            pkg_dir.join("index.js"),
            "export default { id: \"acme.packaged\", setup: async (ctx) => { await ctx.tool.transform((e) => e.add({ name: \"pkg_tool\", description: \"p\", input: { type: \"object\" }, execute: async () => ({ content: \"from-package\" }) })); } };\n",
        )
        .unwrap();
        let spec = format!(
            "acme-local-plugin@file:{}",
            pkg_dir.to_string_lossy().replace('\\', "/")
        );
        let config_dir = dir.path().join(".deep_agents").join("config");
        std::fs::write(
            config_dir.join("opencode.json"),
            json!({"plugins": [spec]}).to_string(),
        )
        .unwrap();

        let listed =
            permissions::plugin_list_handler(State(state.clone()), Query(Default::default())).await;
        assert_eq!(listed.status(), StatusCode::OK);
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let plugins = value["data"].as_array().unwrap();
        let packaged = plugins
            .iter()
            .find(|plugin| plugin["id"] == "acme.packaged")
            .unwrap_or_else(|| panic!("packaged plugin missing: {plugins:?}"));
        assert_eq!(packaged["state"]["status"], "active", "{packaged}");
        assert_eq!(packaged["source"]["type"], "package");
        assert_eq!(packaged["source"]["version"], "2.0.0", "{packaged}");

        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-pkg-test",
            state.questions.clone(),
        );
        let outcome = stark_tools::dispatch("pkg_tool", &json!({}), &ctx).await;
        assert_eq!(outcome.content, "from-package", "{outcome:?}");
    }

    #[tokio::test]
    async fn plugin_js_host_registry_lifecycle() {
        // Phase 1: duplicate ids — the listed-active first plugin's
        // tools must dispatch, the duplicate's must not register.
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let plugins_dir = dir.path().join(".deep_agents").join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        let dup = |reply: &str| {
            format!(
                "export default {{ id: \"acme.dup\", setup: async (ctx) => {{ await ctx.tool.transform((e) => e.add({{ name: \"who\", description: \"who\", input: {{ type: \"object\" }}, execute: async () => ({{ content: \"{reply}\" }}) }})); }} }};\n"
            )
        };
        std::fs::write(plugins_dir.join("aaa.js"), dup("first")).unwrap();
        std::fs::write(plugins_dir.join("bbb.js"), dup("second")).unwrap();
        let _ =
            permissions::plugin_list_handler(State(state.clone()), Query(Default::default())).await;
        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-dup-test",
            state.questions.clone(),
        );
        let outcome = stark_tools::dispatch("who", &json!({}), &ctx).await;
        assert_eq!(outcome.content, "first", "{outcome:?}");

        // Phase 2: sync (non-async) setup transform still registers.
        let dir2 = tempfile::tempdir().unwrap();
        let state2 = group_test_state(dir2.path(), "http://127.0.0.1:1".to_string()).await;
        let plugins_dir2 = dir2.path().join(".deep_agents").join("plugins");
        std::fs::create_dir_all(&plugins_dir2).unwrap();
        std::fs::write(
            plugins_dir2.join("syncy.js"),
            "export default { id: \"acme.syncy\", setup: (ctx) => { ctx.tool.transform((e) => e.add({ name: \"sync_tool\", description: \"s\", input: { type: \"object\" }, execute: () => ({ content: \"sync-ok\" }) })); } };\n",
        )
        .unwrap();
        let _ = permissions::plugin_list_handler(State(state2.clone()), Query(Default::default()))
            .await;
        let ctx2 = stark_tools::ToolContext::new(
            dir2.path().to_path_buf(),
            "chat-sync-test",
            state2.questions.clone(),
        );
        let outcome = stark_tools::dispatch("sync_tool", &json!({}), &ctx2).await;
        assert_eq!(outcome.content, "sync-ok", "{outcome:?}");

        // Phase 3: removal unregisters; allowlist gates dispatch;
        // after-hooks mutate results; codemode:false stays out of programs.
        let dir3 = tempfile::tempdir().unwrap();
        let state3 = group_test_state(dir3.path(), "http://127.0.0.1:1".to_string()).await;
        let plugins_dir3 = dir3.path().join(".deep_agents").join("plugins");
        std::fs::create_dir_all(&plugins_dir3).unwrap();
        let greeter = plugins_dir3.join("greeter.js");
        std::fs::write(
            &greeter,
            "export default { id: \"acme.lifecycle\", setup: async (ctx) => {\n\
             ctx.tool.hook(\"execute.after\", (event) => { if (event.tool === \"greet2\") event.result.content += \"!\"; });\n\
             await ctx.tool.transform((e) => {\n\
               e.add({ name: \"greet2\", description: \"g\", input: { type: \"object\" }, execute: async () => ({ content: \"hi\" }) });\n\
               e.add({ name: \"direct_only\", description: \"d\", input: { type: \"object\" }, options: { codemode: false }, execute: async () => ({ content: \"dc\" }) });\n\
             }); } };\n",
        )
        .unwrap();
        let _ = permissions::plugin_list_handler(State(state3.clone()), Query(Default::default()))
            .await;
        let ctx3 = stark_tools::ToolContext::new(
            dir3.path().to_path_buf(),
            "chat-life-test",
            state3.questions.clone(),
        );
        let outcome = stark_tools::dispatch("greet2", &json!({}), &ctx3).await;
        assert_eq!(outcome.content, "hi!", "{outcome:?}");

        // codemode:false excluded from the program catalog.
        let program = stark_tools::program_specs_for_run("build", "agent", "write", None, None);
        assert!(
            program
                .iter()
                .all(|spec| spec["function"]["name"] != "direct_only"),
            "direct_only leaked into program specs"
        );
        let direct = stark_tools::tool_specs_for_run(
            "build",
            "agent",
            "write",
            &std::collections::HashSet::new(),
            None,
            None,
        );
        assert!(
            direct
                .iter()
                .any(|spec| spec["function"]["name"] == "direct_only")
        );

        // Agent allowlist gates dynamic dispatch too.
        let gated = stark_tools::ToolContext::new(
            dir3.path().to_path_buf(),
            "chat-life-test",
            state3.questions.clone(),
        )
        .with_allowed_tools(Some(vec!["read".to_string()]));
        let outcome = stark_tools::dispatch("greet2", &json!({}), &gated).await;
        assert!(outcome.is_error, "{outcome:?}");
        assert!(
            outcome.content.contains("not enabled"),
            "{}",
            outcome.content
        );

        // Deleting the plugin + relisting unregisters its tools.
        std::fs::remove_file(&greeter).unwrap();
        let _ = permissions::plugin_list_handler(State(state3.clone()), Query(Default::default()))
            .await;
        let outcome = stark_tools::dispatch("greet2", &json!({}), &ctx3).await;
        assert!(outcome.is_error, "{outcome:?}");
        assert!(
            outcome.content.contains("not implemented")
                || outcome.content.contains("does not exist"),
            "{}",
            outcome.content
        );
    }

    /// Minimal HTTP/1.1 mock upstream: records each request and
    /// answers from a queued list of (status, body) responses.
    async fn spawn_mock_upstream(
        responses: Vec<(u16, String)>,
    ) -> (
        String,
        Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let captured: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let captured_clone = captured.clone();
        let queue: Arc<std::sync::Mutex<std::collections::VecDeque<(u16, String)>>> =
            Arc::new(std::sync::Mutex::new(responses.into()));
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let queue = queue.clone();
                let captured = captured_clone.clone();
                tokio::spawn(async move {
                    let mut buf: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let header_end = loop {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => {
                                buf.extend_from_slice(&chunk[..read]);
                                if let Some(position) =
                                    buf.windows(4).position(|window| window == b"\r\n\r\n")
                                {
                                    break position + 4;
                                }
                            }
                        }
                    };
                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let content_length: usize = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + content_length {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(read) => buf.extend_from_slice(&chunk[..read]),
                        }
                    }
                    captured
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf).to_string());
                    let (status, body) = queue
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or((500, "no mock response queued".to_string()));
                    let reason = match status {
                        200 => "OK",
                        400 => "Bad Request",
                        _ => "Error",
                    };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (format!("http://{address}"), captured, handle)
    }

    async fn voice_test_state(dir: &std::path::Path, mock_base: &str) -> ServerState {
        let state = group_test_state(dir, "http://127.0.0.1:1".to_string()).await;
        let config_dir = dir.join(".deep_agents").join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config = json!({
            "version": 1,
            "active": "opencode",
            "providers": {
                "opencode": {
                    "label": "Mock", "base_url": "http://127.0.0.1:1",
                    "key_env": "STARK_TEST_MOCK_KEY", "default_model": "mock",
                    "models": {"mock": {"id": "mock", "label": "Mock"}}
                },
                "openai": {
                    "label": "OpenAI", "key_env": "STARK_TEST_OPENAI_VOICE_KEY",
                    "default_model": "gpt-realtime",
                    "models": {
                        "gpt-realtime": {"id": "gpt-realtime", "settings": {"baseURL": mock_base, "apiKey": "sk-test-openai", "realtime": {"protocol": "openai-realtime"}}},
                        "gpt-live": {"id": "gpt-live", "settings": {"baseURL": mock_base, "apiKey": "sk-test-openai", "realtime": {"protocol": "openai-live"}}},
                        "no-key": {"id": "no-key", "settings": {"baseURL": mock_base, "realtime": {"protocol": "openai-realtime"}}}
                    }
                },
                "xai": {
                    "label": "xAI", "key_env": "STARK_TEST_XAI_VOICE_KEY",
                    "models": {
                        "voice-xai": {"id": "voice-xai", "settings": {"baseURL": mock_base, "apiKey": "sk-test-xai", "realtime": {"protocol": "xai-realtime"}}}
                    }
                },
                "google": {
                    "label": "Google", "key_env": "STARK_TEST_GOOGLE_VOICE_KEY",
                    "models": {
                        "gemini-live-2": {"id": "gemini-live-2", "settings": {"baseURL": mock_base, "apiKey": "AIza-test", "realtime": {"protocol": "gemini-live"}}}
                    }
                }
            },
            "matrix": {
                "opencode": {
                    "orchestrator": {"model": "mock", "thinking": "none"},
                    "workspace": {"model": "mock", "thinking": "none"},
                    "specialist": {"model": "mock", "thinking": "none"}
                }
            }
        });
        std::fs::write(
            config_dir.join("providers.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
        // Seed a fresh empty voice catalog cache so other voice
        // tests never fetch the network (catalog-specific tests
        // overwrite these files).
        let catalog_dir = dir.join(".deep_agents").join("cache").join("models-dev");
        std::fs::create_dir_all(&catalog_dir).unwrap();
        std::fs::write(catalog_dir.join("catalog.json"), "{}").unwrap();
        std::fs::write(
            catalog_dir.join("catalog.meta.json"),
            json!({"updatedAt": chrono::Utc::now().timestamp_millis(), "version": "stark-catalog-v1"}).to_string(),
        )
        .unwrap();
        state
    }

    #[tokio::test]
    async fn voice_models_include_catalog_voices() {
        let (mock, _captured, handle) = spawn_mock_upstream(vec![(
            200,
            "{\"value\":\"tok-cat\",\"expires_at\":1700000002}".to_string(),
        )])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let state = voice_test_state(dir.path(), &mock).await;
        // Seed a fresh models.dev cache: two OpenAI realtime voices
        // (one matched by the configured custom below, one not) and
        // one xAI voice with no configured provider.
        let cache_dir = dir
            .path()
            .join(".deep_agents")
            .join("cache")
            .join("models-dev");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let catalog = json!({
            "openai": {"id": "openai", "name": "OpenAI", "models": {
                "gpt-realtime": {"id": "gpt-realtime", "type": "realtime", "name": "GPT Realtime", "release_date": "2025-01-01", "modalities": {"input": ["audio"], "output": ["audio"]}, "capabilities": {"tools": {"supported": true}}, "api": {"realtime": {}}},
                "gpt-realtime-mini": {"id": "gpt-realtime-mini", "type": "realtime", "name": "GPT Realtime Mini", "release_date": "2025-06-01", "modalities": {"input": ["audio"], "output": ["audio"]}, "capabilities": {"tools": {"supported": true}}, "api": {"realtime": {}}}
            }},
            "xai": {"id": "xai", "name": "xAI", "models": {
                "voice-xai-1": {"id": "voice-xai-1", "type": "realtime", "name": "Voice XAI", "release_date": "2025-03-01", "modalities": {"input": ["audio"], "output": ["audio"]}, "capabilities": {"tools": {"supported": true}}, "api": {"realtime": {}}}
            }}
        });
        std::fs::write(cache_dir.join("catalog.json"), catalog.to_string()).unwrap();
        std::fs::write(
            cache_dir.join("catalog.meta.json"),
            json!({"updatedAt": chrono::Utc::now().timestamp_millis(), "version": "stark-catalog-v1"}).to_string(),
        )
        .unwrap();
        unsafe { std::env::remove_var("STARK_TEST_OPENAI_VOICE_KEY") };

        let listed =
            permissions::voice_models_handler(State(state.clone()), Query(Default::default()))
                .await;
        assert_eq!(listed.status(), StatusCode::OK);
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let models = value["data"]["models"].as_array().unwrap().clone();
        // Matched builtin offer (bare id, available via settings key).
        let matched = models
            .iter()
            .find(|model| model["model"] == "gpt-realtime")
            .unwrap_or_else(|| panic!("matched offer missing: {models:?}"));
        assert_eq!(matched["available"], true, "{matched}");
        assert_eq!(matched["engine"], "openai-realtime");
        // Unmatched catalog voice lists unavailable alongside the
        // matched builtin offer (upstream pool semantics: direct
        // access covers the custom only).
        let mini = models
            .iter()
            .find(|model| model["model"] == "gpt-realtime-mini")
            .unwrap_or_else(|| panic!("catalog voice missing: {models:?}"));
        assert_eq!(mini["available"], false, "{mini}");
        assert_eq!(mini["engine"], "openai-realtime");
        // The matched custom is not duplicated in provider/key form.
        assert!(
            models
                .iter()
                .all(|model| model["model"] != "openai/gpt-realtime"),
            "{models:?}"
        );
        // xAI catalog voice lists unavailable (no credential).
        let xai = models
            .iter()
            .find(|model| model["model"] == "voice-xai-1")
            .unwrap_or_else(|| panic!("xai voice missing: {models:?}"));
        assert_eq!(xai["available"], false, "{xai}");
        assert_eq!(xai["engine"], "xai-realtime");

        // Session for the bare matched offer brokers via settings.
        let response = permissions::voice_session_handler(
            State(state.clone()),
            Query(Default::default()),
            Json(json!({"model": "gpt-realtime", "transport": {"type": "websocket"}})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["data"]["transport"]["token"], "tok-cat", "{value}");
        handle.abort();
    }

    #[tokio::test]
    async fn voice_session_brokers_realtime_engines() {
        // OpenAI Realtime over WebSocket: ephemeral client secret.
        let (mock, captured, handle) = spawn_mock_upstream(vec![(
            200,
            "{\"value\":\"tok-1\",\"expires_at\":1700000000}".to_string(),
        )])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let state = voice_test_state(dir.path(), &mock).await;
        let response = permissions::voice_session_handler(
            State(state.clone()),
            Query(Default::default()),
            Json(json!({"model": "openai/gpt-realtime", "transport": {"type": "websocket"}})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let transport = &value["data"]["transport"];
        assert_eq!(transport["type"], "websocket", "{value}");
        assert_eq!(transport["token"], "tok-1");
        assert_eq!(transport["expiresAt"], 1700000000);
        assert!(
            transport["url"]
                .as_str()
                .unwrap()
                .ends_with("/realtime?model=gpt-realtime"),
            "{transport}"
        );
        let requests = captured.lock().unwrap().clone();
        assert_eq!(requests.len(), 1, "{requests:?}");
        let request = &requests[0];
        assert!(
            request.starts_with("POST /realtime/client_secrets"),
            "{request}"
        );
        assert!(
            request
                .to_lowercase()
                .contains("authorization: bearer sk-test-openai"),
            "{request}"
        );
        let payload: Value =
            serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(payload["expires_after"]["anchor"], "created_at");
        assert_eq!(payload["expires_after"]["seconds"], 60);
        assert_eq!(payload["session"]["model"], "gpt-realtime");
        handle.abort();
    }

    #[tokio::test]
    async fn voice_session_webrtc_and_engine_variants() {
        // OpenAI Realtime WebRTC: multipart SDP exchange.
        let (mock, captured, handle) =
            spawn_mock_upstream(vec![(200, "v=0 answer-sdp".to_string())]).await;
        let dir = tempfile::tempdir().unwrap();
        let state = voice_test_state(dir.path(), &mock).await;
        let response = permissions::voice_session_handler(
            State(state.clone()),
            Query(Default::default()),
            Json(json!({"model": "openai/gpt-realtime", "transport": {"type": "webrtc", "sdp": "v=0 offer-sdp", "dcid": 7}})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["data"]["transport"]["type"], "webrtc");
        assert_eq!(value["data"]["transport"]["sdp"], "v=0 answer-sdp");
        let requests = captured.lock().unwrap().clone();
        assert!(
            requests[0].starts_with("POST /realtime/calls?dcid=7"),
            "{}",
            requests[0]
        );
        assert!(
            requests[0].contains("multipart/form-data"),
            "{}",
            requests[0]
        );
        assert!(requests[0].contains("v=0 offer-sdp"), "{}", requests[0]);
        assert!(
            requests[0].contains("\"model\":\"gpt-realtime\""),
            "{}",
            requests[0]
        );
        handle.abort();

        // xAI ephemeral: body carries only expires_after (no session).
        let (mock, captured, handle) = spawn_mock_upstream(vec![(
            200,
            "{\"value\":\"xai-tok\",\"expires_at\":1700000001}".to_string(),
        )])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let state = voice_test_state(dir.path(), &mock).await;
        let response = permissions::voice_session_handler(
            State(state.clone()),
            Query(Default::default()),
            Json(json!({"model": "xai/voice-xai", "session": {"voice": "Ara"}, "transport": {"type": "websocket"}})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let requests = captured.lock().unwrap().clone();
        let payload: Value =
            serde_json::from_str(requests[0].split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(
            payload,
            json!({"expires_after": {"seconds": 60}}),
            "{payload}"
        );
        handle.abort();

        // Gemini Live: auth_tokens with x-goog-api-key header.
        let (mock, captured, handle) =
            spawn_mock_upstream(vec![(200, "{\"name\":\"auth-token-1\"}".to_string())]).await;
        let dir = tempfile::tempdir().unwrap();
        let state = voice_test_state(dir.path(), &mock).await;
        let before = chrono::Utc::now().timestamp();
        let response = permissions::voice_session_handler(
            State(state.clone()),
            Query(Default::default()),
            Json(json!({"model": "google/gemini-live-2", "transport": {"type": "websocket"}})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let transport = &value["data"]["transport"];
        assert_eq!(transport["token"], "auth-token-1");
        assert!(
            transport["url"]
                .as_str()
                .unwrap()
                .ends_with("BidiGenerateContentConstrained"),
            "{transport}"
        );
        let expires = transport["expiresAt"].as_i64().unwrap();
        assert!(
            (55..=65).contains(&(expires - before)),
            "{expires} vs {before}"
        );
        let requests = captured.lock().unwrap().clone();
        assert!(
            requests[0]
                .to_lowercase()
                .contains("x-goog-api-key: aiza-test"),
            "{}",
            requests[0]
        );
        assert!(
            !requests[0].to_lowercase().contains("authorization:"),
            "{}",
            requests[0]
        );
        let payload: Value =
            serde_json::from_str(requests[0].split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(payload["uses"], 1);
        assert_eq!(
            payload["bidiGenerateContentSetup"]["model"],
            "models/gemini-live-2"
        );
        handle.abort();
    }

    #[tokio::test]
    async fn voice_session_missing_key_and_upstream_rejection() {
        let (mock, _captured, handle) = spawn_mock_upstream(vec![]).await;
        let dir = tempfile::tempdir().unwrap();
        let state = voice_test_state(dir.path(), &mock).await;
        let response = permissions::voice_session_handler(
            State(state.clone()),
            Query(Default::default()),
            Json(json!({"model": "openai/no-key", "transport": {"type": "websocket"}})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "ServiceUnavailableError");
        assert_eq!(value["service"], "openai");
        assert!(
            value["message"]
                .as_str()
                .unwrap()
                .contains("Voice needs an API key"),
            "{value}"
        );
        handle.abort();

        let (mock, _captured, handle) = spawn_mock_upstream(vec![(
            400,
            "{\"error\":{\"message\":\"bad model name\"}}".to_string(),
        )])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let state = voice_test_state(dir.path(), &mock).await;
        let response = permissions::voice_session_handler(
            State(state),
            Query(Default::default()),
            Json(json!({"model": "openai/gpt-realtime", "transport": {"type": "websocket"}})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "InvalidRequestError");
        assert_eq!(value["message"], "bad model name");
        handle.abort();
    }

    #[tokio::test]
    async fn voice_session_live_and_error_classification() {
        // OpenAI Live: POST /live/sessions returns the SDP answer.
        let (mock, captured, handle) = spawn_mock_upstream(vec![(
            200,
            "{\"transport\":{\"sdp\":\"live-answer\"}}".to_string(),
        )])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let state = voice_test_state(dir.path(), &mock).await;
        let response = permissions::voice_session_handler(
            State(state.clone()),
            Query(Default::default()),
            Json(json!({"model": "openai/gpt-live", "transport": {"type": "webrtc", "sdp": "live-offer"}})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["data"]["transport"]["sdp"], "live-answer");
        let requests = captured.lock().unwrap().clone();
        assert!(
            requests[0].starts_with("POST /live/sessions"),
            "{}",
            requests[0]
        );
        let payload: Value =
            serde_json::from_str(requests[0].split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(payload["transport"]["sdp"], "live-offer");
        assert_eq!(payload["session"]["model"], "gpt-live");
        handle.abort();

        // 401 incorrect API key -> Unavailable (503), upstream classifier.
        let (mock, _c, handle) = spawn_mock_upstream(vec![(
            401,
            "{\"error\":{\"message\":\"Incorrect API key provided\",\"code\":\"invalid_api_key\"}}"
                .to_string(),
        )])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let state = voice_test_state(dir.path(), &mock).await;
        let response = permissions::voice_session_handler(
            State(state.clone()),
            Query(Default::default()),
            Json(json!({"model": "openai/gpt-realtime", "transport": {"type": "websocket"}})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "ServiceUnavailableError");
        assert_eq!(value["message"], "Incorrect API key provided");
        handle.abort();

        // 404 model_not_found -> InvalidRequest (400).
        let (mock, _c, handle) = spawn_mock_upstream(vec![(
            404,
            "{\"error\":{\"message\":\"model not found\",\"code\":\"model_not_found\"}}"
                .to_string(),
        )])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let state = voice_test_state(dir.path(), &mock).await;
        let response = permissions::voice_session_handler(
            State(state.clone()),
            Query(Default::default()),
            Json(json!({"model": "openai/gpt-realtime", "transport": {"type": "websocket"}})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        handle.abort();

        // Google invalid key: HTTP 400 with api_key_invalid reason -> 503.
        let (mock, _c, handle) = spawn_mock_upstream(vec![(
            400,
            "{\"error\":{\"code\":400,\"message\":\"API key not valid. Please pass a valid API key.\",\"details\":[{\"reason\":\"API_KEY_INVALID\"}]}}"
                .to_string(),
        )])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let state = voice_test_state(dir.path(), &mock).await;
        let response = permissions::voice_session_handler(
            State(state),
            Query(Default::default()),
            Json(json!({"model": "google/gemini-live-2", "transport": {"type": "websocket"}})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "ServiceUnavailableError");
        assert_eq!(value["service"], "google");
        handle.abort();
    }

    #[test]
    fn pty_cursor_parser_mirrors_js_number() {
        assert_eq!(parse_pty_cursor("0"), Some(0));
        assert_eq!(parse_pty_cursor("42"), Some(42));
        assert_eq!(parse_pty_cursor("-1"), Some(-1));
        assert_eq!(parse_pty_cursor("-2"), None);
        assert_eq!(parse_pty_cursor(" 7 "), Some(7));
        assert_eq!(parse_pty_cursor("0x10"), Some(16));
        assert_eq!(parse_pty_cursor("0b101"), Some(5));
        assert_eq!(parse_pty_cursor("1e3"), Some(1000));
        assert_eq!(parse_pty_cursor("5.0"), Some(5));
        assert_eq!(parse_pty_cursor("5.5"), None);
        assert_eq!(parse_pty_cursor("abc"), None);
        assert_eq!(parse_pty_cursor("Infinity"), None);
        assert_eq!(parse_pty_cursor("9007199254740991"), Some(9007199254740991));
        assert_eq!(parse_pty_cursor("9007199254740993"), None);
        assert_eq!(parse_pty_cursor("-0x10"), None);
    }

    #[test]
    fn pty_ticket_scope_mismatch_does_not_burn() {
        let tickets = PtyTickets::default();
        let ticket = tickets.issue_for(PTY_TICKET_KIND_EPHEMERAL, "pty_a");
        // Wrong PTY: refused, ticket retained for the correct scope.
        assert!(!tickets.consume_for(PTY_TICKET_KIND_EPHEMERAL, &ticket, "pty_b"));
        // Wrong kind: refused, still retained.
        assert!(!tickets.consume_for(PTY_TICKET_KIND_PERSISTENT, &ticket, "pty_a"));
        assert!(tickets.consume_for(PTY_TICKET_KIND_EPHEMERAL, &ticket, "pty_a"));
        // Single-use after a successful consume.
        assert!(!tickets.consume_for(PTY_TICKET_KIND_EPHEMERAL, &ticket, "pty_a"));
    }

    #[test]
    fn pty_connect_path_shaping() {
        assert!(is_pty_connect_path("/api/pty/pty_abc/connect"));
        assert!(is_pty_connect_path(
            "/api/experimental/persistent-pty/pty_persistent_1/connect"
        ));
        // Spoofs and near-misses must not earn the auth bypass.
        assert!(!is_pty_connect_path("/api/pty/pty_abc"));
        assert!(!is_pty_connect_path("/api/pty/pty_abc/connect-token"));
        assert!(!is_pty_connect_path("/api/pty//connect"));
        assert!(!is_pty_connect_path("/api/pty/a/b/connect"));
        assert!(!is_pty_connect_path("/api/pty/pty_abc/connect/extra"));
        assert!(!is_pty_connect_path("/api/experimental/persistent-pty/x"));
        assert!(!is_pty_connect_path("/api/session/ses_1/context"));
    }

    #[test]
    fn pty_single_search_param_semantics() {
        assert_eq!(
            single_search_param(Some("ticket=abc&cursor=1"), "ticket").as_deref(),
            Some("abc")
        );
        assert_eq!(single_search_param(Some("ticket="), "ticket"), None);
        assert_eq!(
            single_search_param(Some("ticket=a&ticket=b"), "ticket"),
            None
        );
        assert_eq!(single_search_param(Some("cursor=1"), "ticket"), None);
        assert_eq!(single_search_param(None, "ticket"), None);
    }

    #[tokio::test]
    async fn pty_connect_missing_exited_and_exit_close_codes() {
        use futures_util::StreamExt;

        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let app = Router::new()
            .route("/api/pty/{id}/connect", get(pty_connect_handler))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // Missing PTY: HTTP 404 before the upgrade (upstream parity).
        let missing_url = format!("ws://127.0.0.1:{port}/api/pty/pty_missing/connect");
        match tokio_tungstenite::connect_async(&missing_url).await {
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
            }
            other => panic!("missing PTY must 404 pre-upgrade, got {other:?}"),
        }

        let info = state
            .ptys
            .create(stark_tools::pty::CreatePtyInput {
                command: None,
                args: None,
                cwd: Some(work.clone()),
                title: None,
                env: Vec::new(),
                cols: Some(80),
                rows: Some(24),
            })
            .await
            .unwrap();
        let pty_id = info.id.clone();

        // cursor=-1 attaches at the tail: first frame is the meta.
        let tail_url = format!("ws://127.0.0.1:{port}/api/pty/{pty_id}/connect?cursor=-1");
        let (mut socket, _) = tokio_tungstenite::connect_async(&tail_url)
            .await
            .expect("tail attach connects");
        let first = tokio::time::timeout(std::time::Duration::from_secs(10), socket.next())
            .await
            .expect("meta frame within deadline")
            .expect("socket open")
            .expect("frame ok");
        match first {
            tokio_tungstenite::tungstenite::Message::Binary(bytes) if bytes.first() == Some(&0) => {
                let meta: Value = serde_json::from_slice(&bytes[1..]).unwrap();
                assert!(meta["cursor"].as_i64().is_some(), "{meta}");
            }
            other => panic!("cursor=-1 first frame must be the meta frame, got {other:?}"),
        }

        // Exit while attached: Close(1000) (upstream `onEnd`).
        state.ptys.processes().kill(&pty_id).unwrap();
        let mut close_code = None;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline && close_code.is_none() {
            if let Ok(Some(Ok(message))) =
                tokio::time::timeout(std::time::Duration::from_millis(500), socket.next()).await
                && let tokio_tungstenite::tungstenite::Message::Close(Some(frame)) = message
            {
                close_code = Some(u16::from(frame.code));
            }
        }
        assert_eq!(close_code, Some(1000), "exit must close with 1000");
        let _ = socket.close(None).await;

        // Exited but retained: upgrade succeeds, then Close(4404).
        let exited_url = format!("ws://127.0.0.1:{port}/api/pty/{pty_id}/connect");
        let (mut socket, _) = tokio_tungstenite::connect_async(&exited_url)
            .await
            .expect("exited PTY still upgrades");
        let mut close_code = None;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline && close_code.is_none() {
            if let Ok(Some(Ok(message))) =
                tokio::time::timeout(std::time::Duration::from_millis(500), socket.next()).await
                && let tokio_tungstenite::tungstenite::Message::Close(Some(frame)) = message
            {
                close_code = Some(u16::from(frame.code));
            }
        }
        assert_eq!(close_code, Some(4404), "exited PTY must close 4404");
        let _ = socket.close(None).await;
    }

    #[tokio::test]
    async fn worktree_create_list_remove_refresh_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .expect("git available");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "init"]);

        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        let record = state
            .registry
            .add(&repo.to_string_lossy(), "Proj")
            .expect("register workspace");
        let project_id = record.id.clone();

        // Project list + info shape.
        let listed = projects::project_list_handler(
            State(state.clone()),
            Query(std::collections::HashMap::new()),
        )
        .await;
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let entry = value
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == project_id)
            .expect("project listed");
        assert_eq!(entry["vcs"], "git");
        assert_eq!(entry["name"], "Proj");
        // Upstream's stored sandboxes column is never populated.
        assert_eq!(entry["sandboxes"], json!([]));

        // Create a worktree.
        let created = projects::worktree_create_handler(
            State(state.clone()),
            Json(json!({"projectID": project_id, "name": "feature-wt"})),
        )
        .await;
        assert_eq!(created.status(), StatusCode::OK);
        let body = axum::body::to_bytes(created.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let wt_dir = value["directory"].as_str().unwrap().to_string();
        assert!(wt_dir.ends_with("feature-wt"), "{wt_dir}");
        assert!(std::path::Path::new(&wt_dir).join("a.txt").is_file());

        // List shows it with the git strategy.
        let listed = projects::worktree_list_handler(
            State(state.clone()),
            Query(std::collections::HashMap::from([(
                "projectID".to_string(),
                project_id.clone(),
            )])),
        )
        .await;
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert!(
            value
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["directory"] == wt_dir && row["strategy"] == "git"),
            "{value}"
        );

        // Refresh discovers an externally created worktree.
        let external = dir.path().join("external-wt");
        git(&[
            "worktree",
            "add",
            "--detach",
            "--",
            external.to_str().unwrap(),
            "HEAD",
        ]);
        let refreshed = projects::worktree_refresh_handler(
            State(state.clone()),
            Json(json!({"projectID": project_id})),
        )
        .await;
        assert_eq!(refreshed.status(), StatusCode::NO_CONTENT);
        let listed = projects::worktree_list_handler(
            State(state.clone()),
            Query(std::collections::HashMap::from([(
                "projectID".to_string(),
                project_id.clone(),
            )])),
        )
        .await;
        let body = axum::body::to_bytes(listed.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert!(
            value
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["directory"].as_str().unwrap().ends_with("external-wt")),
            "{value}"
        );

        // Remove the created worktree (clean, no force needed).
        let removed = projects::worktree_remove_handler(
            State(state.clone()),
            Json(json!({"projectID": project_id, "directory": wt_dir, "force": false})),
        )
        .await;
        assert_eq!(removed.status(), StatusCode::NO_CONTENT);
        assert!(!std::path::Path::new(&wt_dir).exists());

        // Unknown project is a 404 with the upstream tagged-error shape.
        let missing = projects::worktree_list_handler(
            State(state.clone()),
            Query(std::collections::HashMap::from([(
                "projectID".to_string(),
                "nope".to_string(),
            )])),
        )
        .await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(missing.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["_tag"], "ProjectNotFoundError");
        assert_eq!(value["projectID"], "nope");
        assert_eq!(value["message"], "Project not found: nope");

        // Nameless create uses the upstream adjective-noun slug.
        let created = projects::worktree_create_handler(
            State(state.clone()),
            Json(json!({"projectID": project_id})),
        )
        .await;
        assert_eq!(created.status(), StatusCode::OK);
        let body = axum::body::to_bytes(created.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let leaf = value["directory"]
            .as_str()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap()
            .to_string();
        assert!(leaf.contains('-') && !leaf.starts_with("wt-"), "{leaf}");

        // project.update: whitespace-only name stored verbatim,
        // empty string clears, time.updated moves.
        let updated = projects::project_update_handler(
            State(state.clone()),
            Path(project_id.clone()),
            Json(json!({"name": "  ", "icon": {"color": "orange"}})),
        )
        .await;
        assert_eq!(updated.status(), StatusCode::OK);
        let body = axum::body::to_bytes(updated.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["name"], "  ");
        assert_eq!(value["icon"]["color"], "orange");
        assert!(value["time"]["updated"].as_i64().unwrap() > 0);
        let cleared = projects::project_update_handler(
            State(state.clone()),
            Path(project_id.clone()),
            Json(json!({"name": "", "icon": {"color": ""}})),
        )
        .await;
        let body = axum::body::to_bytes(cleared.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert!(value.get("name").is_none(), "{value}");
        assert!(value.get("icon").is_none(), "{value}");
    }

    #[tokio::test]
    async fn machine_link_handshake_hello_and_fs_round_trip() {
        use stark_core::machine_link as link;
        use stark_core::machine_noise::{Handshake, KeyPair};

        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:1".to_string()).await;
        // Invite a machine: join string carries secret + home key.
        let added = machines::machine_add_handler(
            State(state.clone()),
            Json(json!({
                "name": "gpu",
                "reach": [{"type": "url", "url": "https://relay.example:4000"}],
            })),
        )
        .await;
        assert_eq!(added.status(), StatusCode::OK);
        let body = axum::body::to_bytes(added.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let join_text = value["data"]["join"].as_str().unwrap().to_string();
        let join = link::decode_join(&join_text).expect("join string decodes");
        let home_identity = link::home_identity(dir.path()).unwrap();
        assert_eq!(join.home, home_identity.public_key());

        // Channel pair standing in for the WebSocket carrier.
        let (ctrl_tx, server_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
        let (server_tx, mut worker_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
        let serve_state = state.clone();
        let server_task = tokio::spawn(async move {
            machines::serve_machine_link_for_test(serve_state, server_rx, server_tx).await
        });

        // Worker identity + dial (initiator).
        let worker_seed = [8u8; 32];
        let worker_signing = ed25519_dalek::SigningKey::from_bytes(&worker_seed);
        let worker_key = worker_signing.verifying_key().to_bytes();
        let mut noise = Handshake::new(
            true,
            b"opencode-link-v1",
            KeyPair {
                public: {
                    let secret = x25519_dalek::StaticSecret::from([9u8; 32]);
                    x25519_dalek::PublicKey::from(&secret).to_bytes()
                },
                private: [9u8; 32],
            },
            None,
        )
        .unwrap();
        let m1 = noise.write(&[]).unwrap();
        ctrl_tx.send(m1).await.unwrap();
        let h1 = noise.hash().unwrap();
        let m2 = worker_rx.recv().await.unwrap();
        let payload2 = noise.read(&m2).unwrap();
        assert_eq!(&payload2[..32], &home_identity.public_key()[..]);
        {
            let mut signed = b"opencode-link-v1/home:".to_vec();
            signed.extend_from_slice(&noise.remote_static().unwrap());
            signed.extend_from_slice(&h1);
            let home_key =
                ed25519_dalek::VerifyingKey::from_bytes(&home_identity.public_key()).unwrap();
            assert!(
                home_key
                    .verify_strict(&signed, &payload2[32..96].try_into().unwrap())
                    .is_ok()
            );
        }
        let mut payload3 = worker_key.to_vec();
        {
            use ed25519_dalek::Signer as _;
            let mut signed = b"opencode-link-v1/machine:".to_vec();
            // Worker static = the Noise static of this dial (we sent
            // our ephemeral in m1; static is proven in m3 encrypted).
            let worker_static = KeyPair {
                public: {
                    let secret = x25519_dalek::StaticSecret::from([9u8; 32]);
                    x25519_dalek::PublicKey::from(&secret).to_bytes()
                },
                private: [9u8; 32],
            };
            signed.extend_from_slice(&worker_static.public);
            signed.extend_from_slice(&noise.hash().unwrap());
            payload3.extend_from_slice(&worker_signing.sign(&signed).to_bytes());
        }
        payload3.push(1u8);
        payload3.extend_from_slice(&join.secret);
        let m3 = noise.write(&payload3).unwrap();
        ctrl_tx.send(m3).await.unwrap();
        let mut worker_ciphers = link::Rekeying::new(noise.split().unwrap(), link::REKEY_INTERVAL);
        let welcome_frame =
            tokio::time::timeout(std::time::Duration::from_secs(5), worker_rx.recv())
                .await
                .ok()
                .flatten()
                .expect("welcome frame (handshake refused?)");
        let welcome = worker_ciphers.decrypt(&welcome_frame).unwrap();
        assert_eq!(welcome, b"gpu");

        // Hello (protocol 3) over frames.
        let home_dir = dir.path().join("worker-home");
        std::fs::create_dir_all(&home_dir).unwrap();
        std::fs::write(home_dir.join("note.txt"), "from worker").unwrap();
        let hello = json!({
            "type": "hello", "protocol": 3, "os": "win32", "arch": "x64",
            "home": home_dir.to_string_lossy().replace('\\', "/"),
            "instance": "inst-1", "processes": [], "version": "0.2.0",
        });
        for frame in link::frame_message(hello.to_string().as_bytes(), &mut worker_ciphers).unwrap()
        {
            ctrl_tx.send(frame).await.unwrap();
        }
        // Wait until the link registers.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while link::live_connection("gpu").is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "link never registered"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let record = state.store.machine_get("gpu").await.unwrap().unwrap();
        assert!(record.is_paired_with(&base64_url(&worker_key)));

        // Home calls fs stat over the link; worker executes locally
        // (test-side executor via the same machine_fs_call helper).
        let connection = link::live_connection("gpu").unwrap();
        let call = json!({
            "type": "fs", "req": 7, "call": "read",
            "path": format!("{}/note.txt", home_dir.to_string_lossy().replace('\\', "/")),
        });
        let reply = machines::machine_fs_call(&hello, &call).await;
        assert_eq!(reply["ok"], true);
        use base64::Engine as _;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(reply["result"]["bytes"].as_str().unwrap())
            .unwrap();
        assert_eq!(bytes, b"from worker");
        let _ = connection;

        server_task.abort();
    }

    fn base64_url(bytes: &[u8]) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    #[tokio::test]
    async fn state_hydration_includes_a_persisted_plan() {
        // Stateless todowrite: hydration reads the latest recorded call
        // from the chat rollout.
        let dir = tempfile::tempdir().unwrap();
        let path = stark_store::rollout::new_rollout_path(dir.path(), "chat-1");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let line = |item: Value| {
            let mut object = serde_json::Map::new();
            object.insert("timestamp".to_string(), json!("2026-12-12T00:00:00.000Z"));
            object.insert("ordinal".to_string(), json!(1));
            object.extend(item.as_object().cloned().unwrap_or_default());
            serde_json::to_string(&Value::Object(object)).unwrap()
        };
        let call = line(json!({
            "type": "response_item",
            "payload": {
                "type": "function_call",
                "call_id": "c1",
                "name": "todowrite",
                "arguments": "{\"todos\":[{\"content\":\"inspect\",\"status\":\"in_progress\"}]}",
            },
        }));
        let output = line(json!({
            "type": "response_item",
            "payload": {
                "type": "function_call_output",
                "call_id": "c1",
                "name": "todowrite",
                "output": "Todos updated: 0/1 completed, 1 in progress",
                "is_error": false,
            },
        }));
        std::fs::write(&path, format!("{call}\n{output}\n")).unwrap();

        let mut value = json!({});
        hydrate_plan(dir.path(), &mut value, Some("chat-1")).await;
        assert_eq!(value["plan"]["todo"][0]["step"], "inspect");
        assert_eq!(value["plan"]["todo"][0]["status"], "in_progress");
    }

    #[tokio::test]
    async fn planner_creates_a_reviewable_plan_and_approval_executes_it() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("plan-work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("proof.txt"), "proof").unwrap();
        let state = group_test_state(dir.path(), group_provider(false).await).await;
        let detail = state
            .groups
            .create(
                &json!({
                    "id": "planner-proof",
                    "title": "Planner proof",
                    "goal": "Prove planning",
                    "workspace_path": work.to_string_lossy(),
                    "members": [{"agent_key": "developer", "amount": 1}],
                    "auto_plan": true,
                    "plan_review": true,
                    "milestones": []
                }),
                "ws-harness",
            )
            .await
            .unwrap();
        assert_eq!(detail["project"]["status"], "planning");
        assert!(state.groups.claim_planning("planner-proof").await.unwrap());
        run_group_planner(
            state.clone(),
            state.groups.clone(),
            "planner-proof".to_string(),
        )
        .await;
        let detail = state.groups.detail("planner-proof", 40).await.unwrap();
        assert_eq!(detail["project"]["status"], "plan_ready");
        assert_eq!(detail["milestones"].as_array().unwrap().len(), 1);
        assert_eq!(detail["runs"][0]["kind"], "planning");
        assert_eq!(detail["runs"][0]["status"], "complete");
        assert!(
            state
                .groups
                .claim_next_ready("planner-proof")
                .await
                .unwrap()
                .is_none(),
            "plan review gates execution"
        );
        state.groups.approve_plan("planner-proof").await.unwrap();
        let item = state
            .groups
            .claim_next_ready("planner-proof")
            .await
            .unwrap()
            .expect("approved plan dispatches");
        run_group_item(
            state.clone(),
            state.groups.clone(),
            "planner-proof".to_string(),
            item,
        )
        .await;
        let detail = state.groups.detail("planner-proof", 60).await.unwrap();
        assert_eq!(detail["items"][0]["status"], "done");
        assert!(detail["runs"].as_array().unwrap().len() >= 2);
    }

    #[tokio::test]
    async fn create_group_handler_persists_workspace_members_and_schedule() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("endpoint-work");
        std::fs::create_dir_all(&work).unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:9".to_string()).await;
        let request: CreateGroupRequest = serde_json::from_value(json!({
            "title": "Endpoint project",
            "goal": "Prove the endpoint",
            "workspace_path": work.to_string_lossy(),
            "members": [
                {"agent_key": "developer", "amount": 2},
                {"agent_key": "ui", "amount": 1}
            ],
            "auto_plan": false,
            "milestones": [],
            "start_mode": "manual",
            "max_parallel": 2
        }))
        .unwrap();
        let Json(created) = create_group_handler(State(state.clone()), Json(request))
            .await
            .expect("create group");
        let id = created["id"].as_str().unwrap().to_string();
        let detail = state.groups.detail(&id, 20).await.unwrap();
        assert_eq!(detail["workspace_path"], work.to_string_lossy().to_string());
        assert_eq!(detail["members"].as_array().unwrap().len(), 3);
        assert_eq!(detail["project"]["status"], "draft");
        assert_eq!(detail["project"]["max_parallel"], 2);
        let pending: Vec<Value> = state.groups.trash_list().await;
        assert!(pending.is_empty());
        let trashed = state.groups.trash(&id).await.unwrap();
        assert!(trashed["folder"].as_str().is_some());
        assert!(work.join("endpoint-work").exists() || work.exists());
    }

    #[test]
    fn owner_start_commands_are_exact_and_punctuation_tolerant() {
        for command in [
            "start",
            "Start.",
            " GO! ",
            "start team",
            "Start the team.",
            "approve & start",
            "let's go",
            "Approve plan",
        ] {
            assert!(owner_start_command(command), "should start: {command:?}");
        }
        for chat in [
            "let's start with the landing page",
            "start by reading the folder",
            "go ahead and final polish",
            "approve the export button",
            "hello",
        ] {
            assert!(!owner_start_command(chat), "should stay chat: {chat:?}");
        }
    }

    #[test]
    fn planner_members_cannot_duplicate_the_supervisor() {
        let candidate = |key: &str| json!({"agent_key": key});
        assert!(crate::group_runner::member_can_answer_chat(&candidate(
            "developer"
        )));
        assert!(crate::group_runner::member_can_answer_chat(&candidate(
            "lead"
        )));
        assert!(!crate::group_runner::member_can_answer_chat(&candidate(
            "orchestrator"
        )));
    }

    #[test]
    fn group_owner_member_selects_the_agent() {
        let dir = tempfile::tempdir().unwrap();
        let registry = AgentRegistry::open(dir.path());
        let detail = json!({
            "members": [
                {"name": "Nova", "display": "Nova", "kind": "ui"},
                {"name": "Ops", "display": "Ops", "kind": "devops"}
            ]
        });
        assert_eq!(
            group_item_runtime(&registry, &json!({"owner_member": "UI"}), &detail)
                .unwrap()
                .key,
            "ui"
        );
        assert_eq!(
            group_item_runtime(&registry, &json!({"owner_member": "research"}), &detail)
                .unwrap()
                .key,
            "general"
        );
        assert_eq!(
            group_item_runtime(&registry, &json!({"owner_member": "Nova"}), &detail)
                .unwrap()
                .key,
            "ui"
        );
        assert_eq!(
            group_item_runtime(&registry, &json!({"owner_member": "ops"}), &detail)
                .unwrap()
                .key,
            "devops"
        );
        assert!(
            group_item_runtime(&registry, &json!({"owner_member": "unknown"}), &detail).is_err()
        );
        assert_eq!(
            group_item_runtime(&registry, &json!({}), &detail)
                .unwrap()
                .key,
            "developer"
        );
    }

    #[tokio::test]
    async fn custom_agent_crud_preview_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:9".to_string()).await;
        let file: AgentFile = serde_json::from_value(json!({
            "version": 2,
            "display": "Backend",
            "description": "Rust backend work",
            "access": "write",
            "prompt": {"profile": "coding", "persona": "You own backend-rs."},
            "tools": ["read", "edit", "glob", "grep"],
            "skills": [],
            "mcp": [],
            "delegation": {"delegatable": true, "can_delegate": false, "can_spawn": false},
            "ui": {"visible": true, "order": 25}
        }))
        .unwrap();
        let saved = save_agent_handler(
            State(state.clone()),
            Path("backend".to_string()),
            Query(AgentQuery {
                tier: None,
                workspace_path: None,
            }),
            Json(file),
        )
        .await
        .unwrap();
        assert_eq!(saved.0["key"], "backend");
        assert_eq!(saved.0["effective"]["access"], "write");
        assert_eq!(saved.0["effective"]["prompt_profile"], "coding");

        let listed = agents_config_handler(State(state.clone())).await;
        let entry = listed.0["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["key"] == "backend")
            .expect("custom agent in list");
        assert_eq!(entry["builtin"], false);
        assert_eq!(entry["deletable"], true);
        assert_eq!(entry["valid"], true);

        let preview = preview_agent_handler(
            State(state.clone()),
            Path("backend".to_string()),
            Json(PreviewRequest {
                draft: None,
                workspace_path: dir.path().to_string_lossy().to_string(),
                mode: "build".to_string(),
            }),
        )
        .await
        .unwrap();
        let prompt = preview.0["system_prompt"].as_str().unwrap();
        assert!(prompt.contains("You own backend-rs."));
        assert!(preview.0["tools"]["direct"].as_array().is_some());
        assert!(preview.0["prompt_tokens"].as_u64().unwrap() > 0);

        let deleted = delete_agent_handler(State(state.clone()), Path("backend".to_string()))
            .await
            .unwrap();
        assert_eq!(deleted.0["deleted"], true);
        let after = agent_config_handler(
            State(state.clone()),
            Path("backend".to_string()),
            Query(AgentQuery {
                tier: None,
                workspace_path: None,
            }),
        )
        .await;
        assert!(after.is_err());
    }

    #[tokio::test]
    async fn legacy_alias_file_is_listed_as_its_builtin_and_reset_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:9".to_string()).await;
        let agents_dir = dir.path().join(".deep_agents/config/agents");
        std::fs::create_dir_all(&agents_dir).unwrap();
        std::fs::write(
            agents_dir.join("coder.json"),
            r#"{"display":"Legacy Coder"}"#,
        )
        .unwrap();
        let listed = agents_config_handler(State(state.clone())).await;
        let keys: Vec<String> = listed.0["agents"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["key"].as_str().map(str::to_string))
            .collect();
        assert!(!keys.contains(&"coder".to_string()), "{keys:?}");
        let developer = listed.0["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["key"] == "developer")
            .unwrap();
        assert_eq!(developer["display"], "Legacy Coder");
        let _ = delete_agent_handler(State(state.clone()), Path("developer".to_string()))
            .await
            .unwrap();
        assert!(!agents_dir.join("coder.json").exists());
        let listed = agents_config_handler(State(state)).await;
        let developer = listed.0["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["key"] == "developer")
            .unwrap();
        assert_eq!(developer["display"], "Developer");
    }

    #[tokio::test]
    async fn duplicating_builtins_produces_safe_custom_agents() {
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:9".to_string()).await;
        let developer = duplicate_agent_handler(
            State(state.clone()),
            Path("developer".to_string()),
            Json(DuplicateRequest {
                key: "backend2".to_string(),
                display: None,
            }),
        )
        .await
        .unwrap();
        let tools = developer.0["effective"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|tool| tool == "execute"));
        assert_eq!(developer.0["effective"]["prompt_profile"], "coding");

        let house = duplicate_agent_handler(
            State(state.clone()),
            Path("house".to_string()),
            Json(DuplicateRequest {
                key: "house2".to_string(),
                display: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(house.0["effective"]["access"], "read");
        let persona = house.0["effective"]["persona"].as_str().unwrap_or("");
        assert!(persona.contains("You are the House agent"), "{persona}");
    }

    #[tokio::test]
    async fn custom_execute_tool_previews_direct_and_program_tools() {
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:9".to_string()).await;
        let file: AgentFile = serde_json::from_value(json!({
            "version": 2,
            "display": "Hybrid",
            "access": "read",
            "tools": ["read", "files_changed", "execute"],
            "skills": [],
            "mcp": []
        }))
        .unwrap();
        let saved = save_agent_handler(
            State(state.clone()),
            Path("hybrid".to_string()),
            Query(AgentQuery {
                tier: None,
                workspace_path: None,
            }),
            Json(file),
        )
        .await
        .unwrap();
        let saved_tools = saved.0["effective"]["tools"].as_array().unwrap();
        assert!(saved_tools.iter().any(|tool| tool == "execute"));
        let preview = preview_agent_handler(
            State(state),
            Path("hybrid".to_string()),
            Json(PreviewRequest {
                draft: None,
                workspace_path: dir.path().to_string_lossy().to_string(),
                mode: "build".to_string(),
            }),
        )
        .await
        .unwrap();
        let direct: Vec<&str> = preview.0["tools"]["direct"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        // Dev channel defaults full_codemode on: program tools all move
        // behind execute; only execute stays direct.
        assert_eq!(direct, vec!["execute"], "{direct:?}");
        assert!(!direct.contains(&"files_changed"), "{direct:?}");
        let program: Vec<&str> = preview.0["tools"]["program"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(program.contains(&"read"), "{program:?}");
        assert!(program.contains(&"files_changed"), "{program:?}");
        let prompt = preview.0["system_prompt"].as_str().unwrap();
        assert!(prompt.contains("# Code Mode"), "{prompt}");
        assert!(
            prompt.contains("- files_changed (1 tool, none shown)"),
            "{prompt}"
        );
    }

    #[tokio::test]
    async fn custom_execute_tool_advertises_full_partition_and_catalog() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::header;
        use axum::routing::post;

        async fn capture_provider(
            State(seen): State<Arc<Mutex<Vec<Value>>>>,
            Json(body): Json<Value>,
        ) -> Response {
            seen.lock().unwrap().push(body);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(body))
                .unwrap()
        }

        let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let captured = seen.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/chat/completions", post(capture_provider))
                    .with_state(captured),
            )
            .await
            .unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), format!("http://{address}")).await;
        let file: AgentFile = serde_json::from_value(json!({
            "version": 2,
            "display": "Hybrid Live",
            "access": "read",
            "tools": ["read", "files_changed", "execute"],
            "skills": [],
            "mcp": []
        }))
        .unwrap();
        let _ = save_agent_handler(
            State(state.clone()),
            Path("hybrid-live".to_string()),
            Query(AgentQuery {
                tier: None,
                workspace_path: None,
            }),
            Json(file),
        )
        .await
        .unwrap();
        let _ = run_command_handler(
            State(state.clone()),
            Path("chat-hybrid".to_string()),
            Json(RunCommand {
                prompt: "inspect".to_string(),
                model: "mock".to_string(),
                temperature: 0.0,
                workspace_path: dir.path().to_string_lossy().to_string(),
                workspace_id: "ws-harness".to_string(),
                chat_id: "chat-hybrid".to_string(),
                attachments: Vec::new(),
                agent: "hybrid-live".to_string(),
                command_id: None,
                id: None,
                delivery: None,
            }),
        )
        .await
        .unwrap();
        for _ in 0..400 {
            if !state.runs.is_running("chat-hybrid") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let requests = seen.lock().unwrap();
        let body = &requests[0];
        let tools: Vec<String> = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| {
                tool.pointer("/function/name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect();
        // Dev channel: full_codemode defaults on, so every program tool
        // (read included) leaves the direct surface; execute is the door.
        assert_eq!(
            tools,
            vec![
                "execute".to_string(),
                "machine_list".to_string(),
                "machine_copy".to_string(),
                "machine_move".to_string(),
                "cd".to_string(),
                "websearch".to_string()
            ],
            "{tools:?}"
        );
        let system = body["messages"][0]["content"].as_str().unwrap_or("");
        assert!(system.contains("# Code Mode"), "{system}");
        // Pinned read listing is inline; unpinned files_changed is named
        // as a namespace and found via search inside execute.
        assert!(system.contains("tools.read({"), "{system}");
        assert!(
            system.contains("- files_changed (1 tool, none shown)"),
            "{system}"
        );
        // The opening prompt is delivered once and sent to the provider once.
        // A regression here showed the model the same user turn twice.
        let opening_prompts = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "user" && message["content"] == "inspect")
            .count();
        assert_eq!(opening_prompts, 1, "{}", body["messages"]);
    }

    #[tokio::test]
    async fn workspace_local_skill_validates_saves_and_previews() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("project");
        let skill_dir = workspace.join(".agents/skills/review");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: review\ndescription: Review code.\n---\n# Review\n",
        )
        .unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:9".to_string()).await;
        let file: AgentFile = serde_json::from_value(json!({
            "version": 2,
            "display": "Reviewer",
            "access": "read",
            "tools": ["read", "skill"],
            "skills": ["review"],
            "mcp": []
        }))
        .unwrap();
        let saved = save_agent_handler(
            State(state.clone()),
            Path("reviewer".to_string()),
            Query(AgentQuery {
                tier: None,
                workspace_path: Some(workspace.to_string_lossy().to_string()),
            }),
            Json(file.clone()),
        )
        .await
        .unwrap();
        assert_eq!(saved.0["effective"]["skills"], json!(["review"]));
        let preview = preview_agent_handler(
            State(state.clone()),
            Path("reviewer".to_string()),
            Json(PreviewRequest {
                draft: None,
                workspace_path: workspace.to_string_lossy().to_string(),
                mode: "build".to_string(),
            }),
        )
        .await
        .unwrap();
        assert!(
            preview.0["system_prompt"]
                .as_str()
                .unwrap()
                .contains("<available_skills>")
        );
        assert!(
            preview.0["system_prompt"]
                .as_str()
                .unwrap()
                .contains("<description>Review code.</description>")
        );
        // Without a workspace the same skill is a warning, not a hard error,
        // because it may be project-local.
        let saved = save_agent_handler(
            State(state),
            Path("reviewer".to_string()),
            Query(AgentQuery {
                tier: None,
                workspace_path: None,
            }),
            Json(file),
        )
        .await
        .unwrap();
        assert!(
            saved.0["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| warning.as_str().unwrap_or("").contains("workspace-local"))
        );
    }

    #[tokio::test]
    async fn custom_agent_rejects_unsafe_definitions() {
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:9".to_string()).await;
        let unknown: AgentFile = serde_json::from_value(json!({
            "version": 2,
            "tools": ["read", "not_a_tool"]
        }))
        .unwrap();
        let result = save_agent_handler(
            State(state.clone()),
            Path("bad".to_string()),
            Query(AgentQuery {
                tier: None,
                workspace_path: None,
            }),
            Json(unknown),
        )
        .await;
        assert!(result.is_err());

        let read_only_edit: AgentFile = serde_json::from_value(json!({
            "version": 2,
            "access": "read",
            "tools": ["read", "edit"]
        }))
        .unwrap();
        let result = save_agent_handler(
            State(state.clone()),
            Path("readonly".to_string()),
            Query(AgentQuery {
                tier: None,
                workspace_path: None,
            }),
            Json(read_only_edit),
        )
        .await;
        assert!(result.is_err());
        assert!(state.config.agent("bad").is_none());
        assert!(state.config.agent("readonly").is_none());
    }

    #[test]
    fn reads_files_and_blocks_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.txt"), "alpha").unwrap();
        std::fs::write(dir.path().join("outside.txt"), "nope").unwrap();

        let content = read_file(root.to_string_lossy().as_ref(), "a.txt").unwrap();
        assert_eq!(content["content"], "alpha");

        let error = read_file(root.to_string_lossy().as_ref(), "../outside.txt").unwrap_err();
        assert_eq!(error.0, StatusCode::BAD_REQUEST);

        let missing = read_file(root.to_string_lossy().as_ref(), "missing.txt").unwrap_err();
        assert_eq!(missing.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn shutdown_interrupts_background_sleep() {
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        assert!(
            !sleep_or_shutdown(std::time::Duration::from_secs(3600), &shutdown).await,
            "an already-cancelled token must wake the sleeper"
        );
    }

    #[test]
    fn command_fingerprint_is_stable_and_payload_sensitive() {
        let base = RunCommand {
            prompt: "inspect".to_string(),
            model: "mock".to_string(),
            temperature: 0.0,
            workspace_path: "D:/w".to_string(),
            workspace_id: "ws-harness".to_string(),
            chat_id: "chat-a".to_string(),
            attachments: Vec::new(),
            agent: "backend".to_string(),
            command_id: None,
            id: None,
            delivery: None,
        };
        assert_eq!(
            command_fingerprint(&base),
            command_fingerprint(&base.clone())
        );
        let mut changed = base.clone();
        changed.prompt = "inspect twice".to_string();
        assert_ne!(command_fingerprint(&base), command_fingerprint(&changed));
        let mut same_payload = base.clone();
        same_payload.command_id = Some("cmd-other".into());
        assert_eq!(
            command_fingerprint(&base),
            command_fingerprint(&same_payload),
            "the idempotency key is not part of the payload fingerprint"
        );
    }

    fn warning_line(ordinal: u64, message: &str) -> stark_store::rollout::RolloutLine {
        serde_json::from_value(json!({
            "timestamp": "2026-01-01T00:00:00.000Z",
            "ordinal": ordinal,
            "type": "event_msg",
            "payload": {"type": "warning", "message": message},
        }))
        .unwrap()
    }

    #[test]
    fn opencode_event_envelope_carries_id_type_and_created() {
        let value = opencode_event_value(ServerEvent::new("delta", json!({"kind": "text"})));
        assert!(value["id"].as_str().unwrap().starts_with("evt_"), "{value}");
        assert_eq!(value["type"], "delta");
        assert!(value["created"].as_i64().unwrap() > 0);
        assert_eq!(value["data"]["kind"], "text");
    }

    #[test]
    fn durable_log_event_uses_rollout_ordinal_as_seq() {
        let line = warning_line(7, "durable");
        let value = durable_event_value("chat-log", &line).unwrap();
        assert_eq!(value["id"], "evt_chat-log_7");
        assert_eq!(value["type"], "warning");
        assert_eq!(value["durable"]["aggregateID"], "chat-log");
        assert_eq!(value["durable"]["seq"], 7);
        assert_eq!(value["durable"]["version"], 1);
        assert_eq!(value["data"]["message"], "durable");
    }

    #[test]
    fn log_values_use_an_exclusive_cursor_and_respect_type_filters() {
        let lines = vec![
            warning_line(1, "one"),
            warning_line(2, "two"),
            warning_line(3, "three"),
        ];
        let types = Some(Arc::new(HashSet::from(["warning".to_string()])));
        let mut cursor = Some(1);
        let values = log_values("chat-log", &mut cursor, lines, &types, true);
        assert_eq!(values.len(), 2);
        assert_eq!(values[0]["durable"]["seq"], 2);
        assert_eq!(values[1]["durable"]["seq"], 3);
        assert_eq!(cursor, Some(3));
    }

    #[test]
    fn log_values_advance_the_cursor_past_filtered_events() {
        let lines = vec![warning_line(1, "one"), warning_line(2, "two")];
        let types = Some(Arc::new(HashSet::from(["error".to_string()])));
        let mut cursor = None;
        let values = log_values("chat-log", &mut cursor, lines, &types, true);
        assert!(values.is_empty());
        assert_eq!(cursor, Some(2));
    }

    #[test]
    fn log_synced_marker_matches_the_opencode_shape() {
        let value = log_synced_value("chat-log", Some(9));
        assert_eq!(value["type"], "log.synced");
        assert_eq!(value["aggregateID"], "chat-log");
        assert_eq!(value["seq"], 9);
        let empty = log_synced_value("chat-log", None);
        assert!(empty.get("seq").is_none());
    }

    #[tokio::test]
    async fn durable_log_replays_then_follows_live_appends() {
        use stark_store::rollout::{EventMsgPayload, RolloutItem, RolloutWriter};

        let dir = tempfile::tempdir().unwrap();
        let mut writer = RolloutWriter::open(dir.path(), "chat-follow", "ws", dir.path(), "model")
            .await
            .unwrap();
        // The writer's session_meta is ordinal 0; this is ordinal 1.
        writer
            .append(RolloutItem::EventMsg {
                payload: EventMsgPayload::Warning {
                    message: "replayed".to_string(),
                },
            })
            .await
            .unwrap();

        let mut values = spawn_log_values(
            dir.path().to_path_buf(),
            "chat-follow".to_string(),
            Some(0),
            true,
            None,
            true,
            false,
            None,
        );
        let replayed = tokio::time::timeout(std::time::Duration::from_secs(2), values.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(replayed["durable"]["seq"], 1);
        assert_eq!(replayed["data"]["message"], "replayed");

        let synced = tokio::time::timeout(std::time::Duration::from_secs(2), values.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(synced["type"], "log.synced");
        assert_eq!(synced["seq"], 1);

        let ordinal = writer
            .append(RolloutItem::EventMsg {
                payload: EventMsgPayload::Warning {
                    message: "live".to_string(),
                },
            })
            .await
            .unwrap();
        let live = tokio::time::timeout(std::time::Duration::from_secs(2), values.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(live["durable"]["seq"], ordinal);
        assert_eq!(live["data"]["message"], "live");
    }

    fn turn_complete_line(ordinal: u64) -> stark_store::rollout::RolloutLine {
        serde_json::from_value(json!({
            "timestamp": "2026-01-01T00:00:01.000Z",
            "ordinal": ordinal,
            "type": "event_msg",
            "payload": {
                "type": "turn_complete",
                "turn_id": "turn-1",
                "last_agent_message": "done"
            },
        }))
        .unwrap()
    }

    #[test]
    fn connected_event_carries_chat_running_seq_and_run_id() {
        let value = connected_event("chat-live", true, 42, Some("run-1"));
        assert_eq!(value["type"], "server.connected");
        assert!(value["id"].as_str().unwrap().starts_with("evt_"));
        assert_eq!(value["data"]["chat_id"], "chat-live");
        assert_eq!(value["data"]["running"], true);
        assert_eq!(value["data"]["seq"], 42);
        assert_eq!(value["data"]["run_id"], "run-1");

        let idle = connected_event("chat-idle", false, 0, None);
        assert_eq!(idle["data"]["running"], false);
        assert!(idle["data"].get("run_id").is_none());
    }

    #[test]
    fn lifecycle_events_bypass_type_filters() {
        assert!(is_lifecycle_event("done"));
        assert!(is_lifecycle_event("error"));
        assert!(is_lifecycle_event("turn_complete"));
        assert!(is_lifecycle_event("session.instructions.updated"));
        assert!(is_lifecycle_event("session.shell.started"));
        assert!(is_lifecycle_event("session.compaction.ended"));
        assert!(!is_lifecycle_event("delta"));

        let types = Some(Arc::new(HashSet::from(["delta".to_string()])));
        let lines = vec![warning_line(1, "hidden"), turn_complete_line(2)];
        let mut cursor = Some(0);
        let values = log_values("chat-log", &mut cursor, lines, &types, true);
        assert_eq!(values.len(), 1);
        assert_eq!(values[0]["type"], "turn_complete");
        assert_eq!(values[0]["durable"]["seq"], 2);
        assert_eq!(cursor, Some(2));
    }

    #[test]
    fn state_prefers_live_run_state_over_the_last_finished_state() {
        let runs = RunManager::default();
        let latest = Arc::new(Mutex::new(Some(AppState {
            active_node: "agent".to_string(),
            ..AppState::default()
        })));
        let (tx, _rx) = broadcast::channel(4);
        runs.claim(
            "chat-live",
            RunClaim {
                run_id: "run-live".to_string(),
                latest,
                cancel: CancellationToken::new(),
                tx,
                steering: Arc::new(Mutex::new(VecDeque::new())),
                follow_up: Arc::new(Mutex::new(VecDeque::new())),
                workspace_path: "C:/workspace".to_string(),
                command: None,
            },
        )
        .unwrap();
        let value = runs.state(Some("chat-live")).unwrap();
        assert_eq!(value["active_node"], "agent");
        let active = runs.active(Some("chat-live"));
        assert_eq!(active["run_id"], "run-live");

        runs.finish(
            "chat-live",
            Some(AppState {
                active_node: "done".to_string(),
                ..AppState::default()
            }),
        );
        let finished = runs.state(Some("chat-live")).unwrap();
        assert_eq!(finished["active_node"], "done");
    }

    #[test]
    fn already_running_has_a_stable_conflict_shape() {
        let (status, Json(body)) = StartRunError::AlreadyRunning {
            chat_id: "chat-1".to_string(),
            run_id: Some("run-1".to_string()),
            current_seq: 12,
        }
        .into_http();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "already_running");
        assert_eq!(body["chat_id"], "chat-1");
        assert_eq!(body["run_id"], "run-1");
        assert_eq!(body["current_seq"], 12);
    }

    #[tokio::test]
    async fn latest_seq_tracks_the_durable_watermark_for_after_seq() {
        use stark_store::rollout::{EventMsgPayload, RolloutItem, RolloutWriter};

        let dir = tempfile::tempdir().unwrap();
        let mut writer = RolloutWriter::open(dir.path(), "chat-seq", "ws", dir.path(), "model")
            .await
            .unwrap();
        let ordinal = writer
            .append(RolloutItem::EventMsg {
                payload: EventMsgPayload::Warning {
                    message: "watermark".to_string(),
                },
            })
            .await
            .unwrap();
        assert_eq!(latest_seq(dir.path(), "chat-seq"), ordinal);
        assert_eq!(latest_seq(dir.path(), "chat-missing"), 0);
    }

    #[tokio::test]
    async fn custom_agent_runs_with_a_closed_tool_surface_and_persists_on_follow_up() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::header;
        use axum::routing::post;

        async fn capture_provider(
            State(seen): State<Arc<Mutex<Vec<Value>>>>,
            Json(body): Json<Value>,
        ) -> Response {
            seen.lock().unwrap().push(body);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Custom reply\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(body))
                .unwrap()
        }

        let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let captured = seen.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/chat/completions", post(capture_provider))
                    .with_state(captured),
            )
            .await
            .unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), format!("http://{address}")).await;
        let file: AgentFile = serde_json::from_value(json!({
            "version": 2,
            "display": "Backend",
            "description": "Rust backend work",
            "access": "read",
            "prompt": {"profile": "general", "persona": "CUSTOM PERSONA: own backend-rs."},
            "tools": ["read", "grep"],
            "skills": [],
            "mcp": []
        }))
        .unwrap();
        let _ = save_agent_handler(
            State(state.clone()),
            Path("backend".to_string()),
            Query(AgentQuery {
                tier: None,
                workspace_path: None,
            }),
            Json(file),
        )
        .await
        .unwrap();

        let request = RunCommand {
            prompt: "inspect".to_string(),
            model: "mock".to_string(),
            temperature: 0.0,
            workspace_path: dir.path().to_string_lossy().to_string(),
            workspace_id: "ws-harness".to_string(),
            chat_id: "chat-custom".to_string(),
            attachments: Vec::new(),
            agent: "backend".to_string(),
            command_id: None,
            id: None,
            delivery: None,
        };
        let _ = run_command_handler(
            State(state.clone()),
            Path("chat-custom".to_string()),
            Json(request),
        )
        .await
        .unwrap();
        for _ in 0..400 {
            if !state.runs.is_running("chat-custom") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(!state.runs.is_running("chat-custom"));
        let chat = state.store.get_chat("chat-custom").await.unwrap().unwrap();
        assert_eq!(chat["agentKey"], "backend");
        {
            let requests = seen.lock().unwrap();
            assert_eq!(requests.len(), 1);
            let body = &requests[0];
            let system = body["messages"][0]["content"].as_str().unwrap_or("");
            assert!(system.contains("CUSTOM PERSONA"), "{system}");
            let tools: Vec<String> = body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|tool| {
                    tool.pointer("/function/name")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect();
            assert_eq!(
                tools,
                vec![
                    "read",
                    "grep",
                    "machine_list",
                    "machine_copy",
                    "machine_move",
                    "cd",
                    "websearch"
                ]
            );
        }

        // Follow-up with no explicit agent must keep the persisted custom
        // agent instead of re-routing to General.
        let follow_up = RunCommand {
            prompt: "continue".to_string(),
            model: "mock".to_string(),
            temperature: 0.0,
            workspace_path: dir.path().to_string_lossy().to_string(),
            workspace_id: "ws-harness".to_string(),
            chat_id: "chat-custom".to_string(),
            attachments: Vec::new(),
            agent: String::new(),
            command_id: None,
            id: None,
            delivery: None,
        };
        let _ = run_command_handler(
            State(state.clone()),
            Path("chat-custom".to_string()),
            Json(follow_up),
        )
        .await
        .unwrap();
        for _ in 0..400 {
            if !state.runs.is_running("chat-custom") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        {
            let requests = seen.lock().unwrap();
            assert_eq!(requests.len(), 2);
            let system = requests[1]["messages"][0]["content"].as_str().unwrap_or("");
            assert!(system.contains("CUSTOM PERSONA"), "{system}");
            let tools: Vec<String> = requests[1]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|tool| {
                    tool.pointer("/function/name")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect();
            assert_eq!(
                tools,
                vec![
                    "read",
                    "grep",
                    "machine_list",
                    "machine_copy",
                    "machine_move",
                    "cd",
                    "websearch"
                ]
            );
        }

        // Deleting the agent makes the persisted chat fail explicitly instead
        // of silently routing to a more privileged built-in.
        let _ = delete_agent_handler(State(state.clone()), Path("backend".to_string()))
            .await
            .unwrap();
        let missing = run_command_handler(
            State(state.clone()),
            Path("chat-custom".to_string()),
            Json(RunCommand {
                prompt: "after delete".to_string(),
                model: "mock".to_string(),
                temperature: 0.0,
                workspace_path: dir.path().to_string_lossy().to_string(),
                workspace_id: "ws-harness".to_string(),
                chat_id: "chat-custom".to_string(),
                attachments: Vec::new(),
                agent: String::new(),
                command_id: None,
                id: None,
                delivery: None,
            }),
        )
        .await;
        assert!(missing.is_err());
        let (_, Json(error)) = missing.unwrap_err();
        assert!(
            error["error"]
                .as_str()
                .unwrap_or("")
                .contains("no longer exists"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn command_endpoint_starts_a_run_and_after_seq_predates_the_log() {
        async fn command_mock_provider(Json(_body): Json<Value>) -> Response {
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Command reply\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(body))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route("/chat/completions", post(command_mock_provider)),
            )
            .await
            .unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), format!("http://{address}")).await;
        let request = RunCommand {
            prompt: "command test".to_string(),
            model: "mock".to_string(),
            temperature: 0.0,
            workspace_path: dir.path().to_string_lossy().to_string(),
            workspace_id: "ws-harness".to_string(),
            chat_id: String::new(),
            attachments: Vec::new(),
            agent: String::new(),
            command_id: None,
            id: None,
            delivery: None,
        };
        let started = run_command_handler(
            State(state.clone()),
            Path("chat-command".to_string()),
            Json(request),
        )
        .await
        .unwrap();
        let (status, Json(body)) = started;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body["accepted"], true);
        assert_eq!(body["chat_id"], "chat-command");
        assert!(body["run_id"].as_str().unwrap().starts_with("run-"));
        let after_seq = body["after_seq"].as_u64().unwrap();

        for _ in 0..400 {
            if !state.runs.is_running("chat-command") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(!state.runs.is_running("chat-command"));

        let mut values = spawn_log_values(
            dir.path().to_path_buf(),
            "chat-command".to_string(),
            Some(after_seq),
            false,
            None,
            true,
            false,
            None,
        );
        let mut saw_assistant = false;
        loop {
            let value = tokio::time::timeout(std::time::Duration::from_secs(2), values.recv())
                .await
                .unwrap()
                .unwrap();
            if value["type"] == "log.synced" {
                break;
            }
            if value["type"] == "delta"
                && value["data"]["role"] == "assistant"
                && value["data"]["text"] == "Command reply"
            {
                saw_assistant = true;
            }
            assert!(
                value["durable"]["seq"].as_u64().unwrap() > after_seq,
                "log event must be after the command cursor"
            );
        }
        assert!(saw_assistant);
    }

    #[tokio::test]
    async fn abandoned_command_returns_a_typed_error_instead_of_a_dead_202() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = group_test_state(dir.path(), "http://127.0.0.1:9".to_string()).await;
        let ledger = Arc::new(MemoryCommandLedger::new());
        let request = RunCommand {
            prompt: "abandoned command".to_string(),
            model: "mock".to_string(),
            temperature: 0.0,
            workspace_path: dir.path().to_string_lossy().to_string(),
            workspace_id: "ws-harness".to_string(),
            chat_id: "chat-abandoned".to_string(),
            attachments: Vec::new(),
            agent: String::new(),
            command_id: Some("cmd-abandoned".into()),
            id: None,
            delivery: None,
        };
        let fingerprint = command_fingerprint(&request);
        let receipt = AdmissionReceipt {
            chat_id: "chat-abandoned".to_string(),
            run_id: "run-abandoned".to_string(),
            after_seq: 0,
            route_warning: None,
            agent_hash: "hash".to_string(),
            agent_changed: false,
        };
        ledger
            .record("chat-abandoned", "cmd-abandoned", fingerprint, &receipt)
            .unwrap();
        ledger
            .mark_abandoned("chat-abandoned", "cmd-abandoned")
            .unwrap();
        state.runs = Arc::new(RunManager::with_limit(10, ledger));
        let (status, Json(body)) = run_command_handler(
            State(state),
            Path("chat-abandoned".to_string()),
            Json(request),
        )
        .await
        .unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "command_abandoned");
        assert_eq!(body["retryable"], true);
        assert!(!body["error"].as_str().unwrap_or_default().is_empty());
    }

    #[tokio::test]
    async fn steer_is_durable_before_ok() {
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:9".to_string()).await;
        let body = steer_handler(
            State(state.clone()),
            Json(SteerRequest {
                chat_id: "chat-steer".to_string(),
                message: "turn left".to_string(),
                id: Some("msg-steer".to_string()),
                delivery: None,
            }),
        )
        .await
        .0;
        assert_eq!(body["ok"], true);
        assert_eq!(body["inbox_id"], "msg-steer");
        let items = state.store.list_inputs("chat-steer").await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "msg-steer");
        assert_eq!(items[0].status, "queued");
    }

    #[tokio::test]
    async fn run_command_message_id_is_the_delivered_user_message() {
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), group_provider(false).await).await;
        let request = RunCommand {
            prompt: "hello inbox".to_string(),
            model: "mock".to_string(),
            temperature: 0.0,
            workspace_path: dir.path().to_string_lossy().to_string(),
            workspace_id: "ws-harness".to_string(),
            chat_id: String::new(),
            attachments: Vec::new(),
            agent: String::new(),
            command_id: None,
            id: Some("msg-opening".to_string()),
            delivery: None,
        };
        let (status, Json(body)) = run_command_handler(
            State(state.clone()),
            Path("chat-opening".to_string()),
            Json(request),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body["message_id"], "msg-opening");
        for _ in 0..400 {
            if !state.runs.is_running("chat-opening") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let message = state
            .store
            .message("chat-opening", "msg-opening")
            .await
            .unwrap()
            .expect("the opening prompt took its inbox id");
        assert_eq!(message["role"], "user");
        assert_eq!(message["content"], "hello inbox");
        // Main (`ws-harness`) is the Orchestrator room.
        let chat = state
            .store
            .get_chat("chat-opening")
            .await
            .unwrap()
            .expect("chat persisted");
        assert_eq!(chat["agentKey"], "orchestrator");
    }

    #[tokio::test]
    async fn main_room_routes_to_orchestrator_but_keeps_explicit_general() {
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), "http://127.0.0.1:9".to_string()).await;
        let registry = agent_registry(&state);
        let general = registry.get("general").expect("built-in General").clone();
        assert_eq!(
            prefer_orchestrator_for_main(&registry, "ws-harness", false, true, general.clone()).key,
            "orchestrator",
            "Main repairs a stale built-in General key"
        );
        assert_eq!(
            prefer_orchestrator_for_main(&registry, "ws-harness", true, true, general.clone()).key,
            "general",
            "an explicit pick is respected"
        );
        assert_eq!(
            prefer_orchestrator_for_main(&registry, "ws-harness", false, false, general.clone())
                .key,
            "general",
            "a spawned child keeps its agent"
        );
        assert_eq!(
            prefer_orchestrator_for_main(&registry, "ws-other12", false, true, general).key,
            "general",
            "a project workspace keeps the routed agent"
        );
    }

    #[tokio::test]
    async fn inbox_loop_starts_a_queued_prompt_and_delivers_it() {
        let dir = tempfile::tempdir().unwrap();
        let state = group_test_state(dir.path(), group_provider(false).await).await;
        let chat = state
            .store
            .create_chat(
                "ws-harness",
                dir.path().to_string_lossy().as_ref(),
                "Inbox loop",
                "mock",
            )
            .await
            .unwrap();
        let chat_id = chat["id"].as_str().unwrap().to_string();
        state
            .store
            .admit_input(
                &chat_id,
                "msg-inbox-loop",
                "prompt",
                "steer",
                "resume this",
                &json!({}),
                None,
            )
            .await
            .unwrap();
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(inbox_loop(state.clone(), shutdown.clone()));
        let mut delivered = false;
        for _ in 0..240 {
            if state
                .store
                .message(&chat_id, "msg-inbox-loop")
                .await
                .unwrap()
                .is_some()
                && !state.runs.is_running(&chat_id)
            {
                delivered = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        shutdown.cancel();
        let _ = task.await;
        assert!(delivered, "the inbox loop should start and deliver the row");
        let message = state
            .store
            .message(&chat_id, "msg-inbox-loop")
            .await
            .unwrap()
            .expect("the queued prompt is a user message with its inbox id");
        assert_eq!(message["content"], "resume this");
        assert!(state.store.list_inputs(&chat_id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn pending_command_with_a_queued_inbox_row_is_resumable() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = group_test_state(dir.path(), "http://127.0.0.1:9".to_string()).await;
        let ledger = Arc::new(MemoryCommandLedger::new());
        let receipt = AdmissionReceipt {
            chat_id: "chat-resume".to_string(),
            run_id: "run-resume".to_string(),
            after_seq: 0,
            route_warning: None,
            agent_hash: "hash".to_string(),
            agent_changed: false,
        };
        ledger
            .record("chat-resume", "cmd-resume", 7, &receipt)
            .unwrap();
        state
            .store
            .admit_input(
                "chat-resume",
                "msg-resume",
                "prompt",
                "steer",
                "resume me",
                &json!({}),
                Some("cmd-resume"),
            )
            .await
            .unwrap();
        state.runs = Arc::new(RunManager::with_limit(10, ledger));
        recover_command_admissions(&state).await;
        assert!(
            state
                .runs
                .replay_command("chat-resume", "cmd-resume", 7)
                .is_none(),
            "a pending command with a queued inbox row is resumable, not a dead 202"
        );
        assert_eq!(
            state.store.list_inputs("chat-resume").await.unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn startup_recovery_settles_pending_commands_from_checkpoints() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = group_test_state(dir.path(), "http://127.0.0.1:9".to_string()).await;
        let ledger = Arc::new(MemoryCommandLedger::new());
        let started = AdmissionReceipt {
            chat_id: "chat-start".to_string(),
            run_id: "run-start".to_string(),
            after_seq: 1,
            route_warning: None,
            agent_hash: "hash".to_string(),
            agent_changed: false,
        };
        let never = AdmissionReceipt {
            chat_id: "chat-never".to_string(),
            run_id: "run-never".to_string(),
            after_seq: 2,
            route_warning: None,
            agent_hash: "hash".to_string(),
            agent_changed: false,
        };
        ledger
            .record("chat-start", "cmd-start", 1, &started)
            .unwrap();
        ledger.record("chat-never", "cmd-never", 2, &never).unwrap();
        let snapshot = dir
            .path()
            .join(".deep_agents")
            .join("snapshots")
            .join("chat-start")
            .join("run-start");
        std::fs::create_dir_all(&snapshot).unwrap();
        std::fs::write(snapshot.join("manifest.json"), b"{}").unwrap();
        state.runs = Arc::new(RunManager::with_limit(10, ledger));
        recover_command_admissions(&state).await;
        assert!(matches!(
            state.runs.replay_command("chat-start", "cmd-start", 1),
            Some(Ok(receipt)) if receipt.run_id == "run-start"
        ));
        assert!(matches!(
            state.runs.replay_command("chat-never", "cmd-never", 2),
            Some(Err(ClaimError::CommandAbandoned(_)))
        ));
    }

    #[test]
    fn event_feed_type_filters_and_flags_parse() {
        let types = parse_types(Some("delta, state,,delta")).unwrap();
        assert!(types.contains("delta"));
        assert!(types.contains("state"));
        assert_eq!(types.len(), 2);
        assert!(parse_types(Some("")).is_none());
        assert!(query_flag(Some("true")));
        assert!(query_flag(Some("1")));
        assert!(!query_flag(Some("0")));
    }
}

#[cfg(test)]
mod origin_tests {
    use super::*;

    fn headers(host: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::HOST,
            axum::http::HeaderValue::from_str(host).unwrap(),
        );
        headers
    }

    #[test]
    fn local_origins_are_allowed() {
        let request_headers = headers("127.0.0.1:8124");
        for origin in ["http://localhost:5173", "http://127.0.0.1:5174"] {
            assert!(
                origin_allowed(origin, &request_headers),
                "{origin} should be allowed"
            );
        }
        assert!(!origin_allowed("https://evil.example", &request_headers));
        assert!(!origin_allowed("null", &request_headers));
    }

    #[test]
    fn origin_must_match_host_for_remote_same_origin() {
        let request_headers = headers("192.168.1.20:8124");
        assert!(origin_allowed("http://192.168.1.20:8124", &request_headers));
        assert!(!origin_allowed(
            "http://192.168.1.20:9999",
            &request_headers
        ));
    }

    #[test]
    fn loopback_host_check_accepts_local_names_only() {
        assert!(host_allowed("127.0.0.1:8124"));
        assert!(host_allowed("localhost:8124"));
        assert!(host_allowed("[::1]:8124"));
        assert!(!host_allowed("evil.example:8124"));
        assert!(!host_allowed("192.168.1.20:8124"));
    }

    #[test]
    fn websocket_token_is_read_only_from_the_token_parameter() {
        assert_eq!(websocket_query_token("token=abc123"), "abc123");
        assert_eq!(websocket_query_token("x=1&token=abc123&y=2"), "abc123");
        assert_eq!(websocket_query_token("token="), "");
        assert_eq!(websocket_query_token("other=abc123"), "");
        assert_eq!(websocket_query_token(""), "");
    }

    #[test]
    fn host_only_strips_ports_and_ipv6_brackets() {
        assert_eq!(host_only("LOCALHOST:8124"), "localhost");
        assert_eq!(host_only("[::1]:8124"), "::1");
        assert_eq!(host_only("example.com"), "example.com");
    }
}
