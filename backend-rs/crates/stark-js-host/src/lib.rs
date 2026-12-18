//! Stark JS plugin host (Phase 11).
//!
//! Embeds QuickJS (via `rquickjs`) and loads external promise-style
//! plugins (`export default { id, setup }`, upstream
//! `@opencode/plugin/promise` shape) discovered by
//! `stark-server`'s plugin inventory. A plugin's `setup(ctx)` runs
//! against a host context with a real `tool` domain
//! (`transform`/`list`/`hook`/`reload`), `session.form` (core
//! `FormService` via a host bridge), `storage`, `options`,
//! `location`, and `plugin.list`, plus registered `app` and
//! server/read ctx domains (`permission` list/get/reply/assert —
//! `permission.hook` throws explicitly since permission.evaluate
//! hooks are not consulted, `credential.activate`,
//! `agent` list/get, `model` list/default, `provider` list/get,
//! `mcp.list`, `reference.list`, and `skill.list`); other upstream
//! domains/members are explicit throwing stubs. Registered tools join
//! the `stark-tools` dynamic-tool registry so they are advertised to
//! models and dispatch like built-ins.
//!
//! Tool execution context: `Tool.Context` receives stamped
//! `messageID`/`id` (`ToolContext.message_id`/`tool_call_id`),
//! `signal` (a real `AbortSignal` view over the call's
//! `ToolContext.cancel` token — `aborted`, `addEventListener`,
//! `removeEventListener`, with abort dispatched once at a JS
//! await/yield pump checkpoint and pending form asks cancelled), and
//! `progress(update)` (emits a `tool_progress` delta tagged with the
//! effective tool name, carrying the update object as metadata; each
//! call replaces the prior progress metadata, matching upstream).
//! Cooperative cancellation only runs at promise-pump yield points;
//! synchronous JS that never awaits cannot be interrupted.
//! `ctx.tool.reload()` replays the plugin's stored `transform`
//! callbacks against a fresh editor and re-registers the resulting
//! tools/overrides/removals/namespaces with `stark-tools`; a failed
//! replay restores the previous registrations. A successful reload
//! drops `ctx.tool.hook` registrations from dispatch until
//! re-registered (a failed reload restores them).
//!
//! Scope boundaries (documented divergences from upstream's
//! Effect/Bun host):
//! - Effect-style plugins (`{ id, effect }`) run through a bundled
//!   subset of the `effect` module (`js/effect_shim.js`): generators
//!   and `Effect.fn`/`fnUntraced`, combinators (catch/match/timeout/
//!   provide/services), real Schedule-driven retry/repeat/schedule,
//!   Context services/references, Layer graph resolution,
//!   scopes/finalizers (including host cleanup draining), fibers
//!   (interruptible at yield/sleep checkpoints), Deferred/Exit/
//!   Duration/Option/Either/Result with Fail/Die/Interrupt cause
//!   fidelity, async-iterable Stream helpers, and a pragmatic Schema
//!   builder (filters, optional/default, records, StructWithRest,
//!   TaggedError, base64 bytes, JSON codecs). Full Effect semantics
//!   beyond this surface and the upstream host's service-provided
//!   domains are not complete.
//! - TypeScript sources are type-stripped by span splicing over
//!   the oxc AST (`ts_strip`): annotations, interfaces, generics,
//!   `as`/`satisfies`/non-null unwraps, type-only imports/exports,
//!   `implements`, and modifier keywords are removed and the
//!   result must re-parse as JS. Enums, namespaces, parameter
//!   properties, and decorators fail the load with a clear
//!   unsupported-syntax error (upstream Bun transpiles fully).
//! - Tool `input` schemas are accepted as plain JSON Schema objects
//!   (`input` or `parameters`); Effect Schema values (inputs and
//!   outputs) are converted to JSON Schema for tool metadata, and
//!   raw/unconvertible Schema values fall back to an open object
//!   schema.
//! - JS has no Node/Bun APIs: `node:*` and unknown bare imports fail
//!   module resolution. `@opencode/plugin*` imports resolve to a
//!   `Plugin.define` identity shim; `effect` imports resolve to the
//!   bundled subset shim (unsupported APIs fail at call time).
//! - `ctx.location.project` is Stark's harness-root invention
//!   (global inventory model). Foreign-tool `update` wraps the
//!   original execute (reachable via `ctx.tool.call`) and
//!   foreign `remove` hides the tool from specs and dispatch;
//!   `namespace()` registrations feed Code Mode catalog
//!   descriptions.
//! - `ctx.app` reports `{name: "stark", version, channel}` from
//!   the crate version and `stark-config` flags channel.
//! - `ctx.permission.hook` throws explicitly: Stark's
//!   `PermissionService` does not consult plugin `permission.evaluate`
//!   hooks. `permission` error tags follow upstream
//!   (`Permission.BlockedError`, `Permission.DeclinedError`,
//!   `Permission.CorrectedError`, `Permission.AlreadyExistsError`,
//!   `Permission.NotFoundError`).
//! - `ctx.skill.list` reads Stark's discovered skills (`skill_summaries`
//!   roots; `autoinvoke: false` skills are omitted; non-file
//!   builtin/MCP skills have an empty `path`/`content`).
//! - Server-backed ctx domains use the global `ContextBridge`
//!   installed by `stark-server` (`ServerContextBridge`); without a
//!   bridge they reject with `ServiceUnavailableError`. `transform`/
//!   `reload` on `skill`/`agent`/`model`/`provider`/`mcp`/`reference`
//!   and their other unimplemented members throw explicit
//!   "not available in the Stark JS host yet" errors; `event`,
//!   `command`, `session` (other than `form`), `shell`, `rpc`,
//!   `worktree`, `vcs`, `websearch`, `integration`, `aisdk`,
//!   `experimental`, and `generate` remain throwing stubs.

mod ts_strip;

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use rquickjs::{
    Ctx, Error as JsError, Function, Module, Object, Promise, Result as JsResult, Runtime,
    Value as JsValue,
    loader::{ImportAttributes, Loader, Resolver},
};
use rquickjs_core as rquickjs;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// What to load: a local plugin file or directory source.
pub struct LocalTarget {
    /// Upstream `Plugin.Source` (`{"type":"local","path":...}`) key.
    pub source_key: String,
    /// Resolved server entrypoint file.
    pub entrypoint: PathBuf,
    /// Plugin root directory (entrypoint's directory for files).
    pub directory: PathBuf,
    /// `ctx.location.directory` for the plugin host context.
    pub location_directory: String,
    /// Configured plugin options (`ctx.options`).
    pub options: Value,
    /// Directory holding the per-plugin storage JSON files.
    pub storage_dir: PathBuf,
}

#[derive(Clone, Debug)]
pub struct GuiBundle {
    pub directory: String,
    pub manifest: String,
    pub revision: String,
    pub options: Value,
}

pub struct LoadedPlugin {
    pub id: String,
    pub source_key: String,
    pub options: Value,
    pub gui: Option<GuiBundle>,
    pub instance: Arc<PluginInstance>,
    /// Tool definitions collected during setup (initial snapshot; runtime
    /// `tool.reload` updates the instance's live registrations, which
    /// `activate` and `apply_registrations` use).
    pub defs: Vec<stark_tools::DynamicToolDef>,
}

// ---------------------------------------------------------------------------
// Form bridge (core FormService exposed to JS `ctx.session.form`)

/// Error returned by the host form bridge. Tags mirror upstream
/// `Form.*Error` Effect TaggedErrors (`Form.NotFoundError`,
/// `Form.AlreadySettledError`, `Form.AlreadyExistsError`,
/// `Form.InvalidAnswerError`, `Form.InvalidFormError`); Stark's
/// `Interrupted` maps to `Form.InterruptedError` and malformed host
/// calls to `InvalidRequestError` (plus `ServiceUnavailableError`
/// when no bridge is installed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormBridgeError {
    pub tag: String,
    pub message: String,
    pub id: Option<String>,
    pub field: Option<String>,
}

impl FormBridgeError {
    pub fn new(tag: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            tag: tag.into(),
            message: message.into(),
            id: None,
            field: None,
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    pub fn with_field(mut self, field: impl Into<String>) -> Self {
        self.field = Some(field.into());
        self
    }

    pub fn to_json(&self) -> Value {
        let mut value = json!({"_tag": self.tag, "message": self.message});
        if let Some(id) = &self.id {
            value["id"] = json!(id);
        }
        if let Some(field) = &self.field {
            value["field"] = json!(field);
        }
        value
    }
}

impl std::fmt::Display for FormBridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.tag, self.message)
    }
}

impl std::error::Error for FormBridgeError {}

pub type FormBridgeFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, FormBridgeError>> + Send + 'a>>;

/// Bridge from the JS host to the server's `FormService`. Implemented
/// by `stark-server`; tests may install a fake on the global slot.
pub trait FormBridge: Send + Sync {
    fn create<'a>(&'a self, input: Value) -> FormBridgeFuture<'a, Value>;
    fn ask<'a>(&'a self, input: Value, cancel: CancellationToken) -> FormBridgeFuture<'a, Value>;
    fn get<'a>(&'a self, id: &'a str) -> FormBridgeFuture<'a, Value>;
    fn state<'a>(&'a self, id: &'a str) -> FormBridgeFuture<'a, Value>;
    fn list<'a>(&'a self, session_id: Option<&'a str>) -> FormBridgeFuture<'a, Value>;
    fn reply<'a>(&'a self, id: &'a str, answer: Value) -> FormBridgeFuture<'a, Value>;
    fn cancel<'a>(&'a self, id: &'a str, message: Option<&'a str>) -> FormBridgeFuture<'a, Value>;
}

fn form_bridge_slot() -> &'static Mutex<Option<Arc<dyn FormBridge>>> {
    static SLOT: OnceLock<Mutex<Option<Arc<dyn FormBridge>>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Installs (or clears) the process-global form bridge used by JS
/// host `formCall`/`formAskStart` callbacks.
pub fn set_form_bridge(bridge: Option<Arc<dyn FormBridge>>) {
    *form_bridge_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = bridge;
}

fn form_bridge() -> Option<Arc<dyn FormBridge>> {
    form_bridge_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Bridge from the JS host to server-backed `ctx` domains
/// (`permission`, `credential`, `agent`, `model`, `provider`, `mcp`,
/// `reference`). Implemented by `stark-server`; tests may install a
/// fake on the global slot. Errors reuse the tagged
/// `FormBridgeError` envelope shape (`{_tag, message, id?, field?}`).
pub type ContextBridgeFuture<'a, T> = FormBridgeFuture<'a, T>;

pub trait ContextBridge: Send + Sync {
    /// Dispatches one domain method. `input` is the method's JSON
    /// payload; the returned JSON is the raw method result (without
    /// the location envelope the host adds for location-scoped lists).
    fn call<'a>(
        &'a self,
        domain: &'a str,
        method: &'a str,
        input: Value,
        cancel: CancellationToken,
    ) -> ContextBridgeFuture<'a, Value>;
}

fn context_bridge_slot() -> &'static Mutex<Option<Arc<dyn ContextBridge>>> {
    static SLOT: OnceLock<Mutex<Option<Arc<dyn ContextBridge>>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Installs (or clears) the process-global ctx-domain bridge used by
/// the JS host `contextCall` callback.
pub fn set_context_bridge(bridge: Option<Arc<dyn ContextBridge>>) {
    *context_bridge_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = bridge;
}

fn context_bridge() -> Option<Arc<dyn ContextBridge>> {
    context_bridge_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

struct InstanceState {
    // The Context owns a clone of the Runtime handle internally, so
    // no separate runtime field is needed to keep it alive.
    context: rquickjs::Context,
}

struct PendingFormAsk {
    cancel: CancellationToken,
    call_id: Option<u64>,
}

struct FormAskCompletion {
    id: u64,
    ok: bool,
    json: String,
}

thread_local! {
    static ACTIVE_FORM_CALL: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// # Safety invariant
/// `PluginInstance` is `Send`/`Sync` only because every access to
/// the QuickJS runtime/context happens under `state`'s mutex, so no
/// two threads ever enter the runtime concurrently; the runtime may
/// migrate between threads between calls (QuickJS itself has no
/// thread affinity, rquickjs's `Rc` handles are conservative).
pub struct PluginInstance {
    state: Mutex<InstanceState>,
    /// Stack of original-dispatch capabilities for override calls
    /// currently executing on this instance (JS `ctx.tool.call`
    /// resolves against the top; nested chains push/pop).
    override_call_stack: Mutex<Vec<stark_tools::OverrideCall>>,
    /// Stack of execution environments for dynamic tool/override calls
    /// currently running on this instance (`host.aborted` and
    /// `host.progress` read the top; hooks/setup have none).
    call_env_stack: Mutex<Vec<stark_tools::DynamicCallEnv>>,
    /// How this plugin's tools/hooks/overrides/namespaces were
    /// registered (host callbacks mutate it; reload replays rules).
    collected: Arc<Mutex<Collected>>,
    /// Whether `activate` has registered this plugin at least once;
    /// `ctx.tool.reload()` re-applies to `stark-tools` only after that.
    activated: AtomicBool,
    /// Snapshot of the previous Collected taken by `reloadBegin` so a
    /// failed transform replay restores the prior registration set.
    reload_backup: Mutex<Option<Collected>>,
    /// This instance's plugin id (set after setup; used to reject
    /// re-entrant calls to own dynamic tools).
    plugin_id: Mutex<Option<String>>,
    /// Thread currently inside `call_promise` (re-entry guard).
    active_thread: Mutex<Option<std::thread::ThreadId>>,
    /// Monotonic id for active JS promise pumps.
    next_call_id: AtomicU64,
    /// Monotonic id for async `FormBridge::ask` requests.
    next_form_ask_id: AtomicU64,
    /// Pending `ask` cancellation tokens keyed by ask id.
    form_pending: Mutex<HashMap<u64, PendingFormAsk>>,
    /// Completions pushed by background ask tasks and drained by the
    /// JS pump (`__starkHostResolveFormAsk`).
    form_completions: Mutex<Vec<FormAskCompletion>>,
    form_completion_signal: Condvar,
}

unsafe impl Send for PluginInstance {}
unsafe impl Sync for PluginInstance {}

#[derive(Clone)]
struct CollectedTool {
    id: String,
    description: String,
    parameters: Value,
    codemode: bool,
    permission: Option<String>,
    output_schema: Option<Value>,
    namespace: Option<String>,
}

#[derive(Default, Clone)]
struct Collected {
    tools: Vec<CollectedTool>,
    before_hooks: usize,
    after_hooks: usize,
    overrides: Vec<(String, stark_tools::OverrideMeta)>,
    removed: Vec<String>,
    namespaces: Vec<(String, String)>,
}

// ---------------------------------------------------------------------------
// Entrypoint resolution (upstream `Host.resolve` approximation)
// ---------------------------------------------------------------------------

const ENTRYPOINT_STEMS: &[&str] = &["server", "index"];
const ENTRYPOINT_EXTS: &[&str] = &["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"];

fn read_manifest(dir: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(dir.join("package.json")).ok()?;
    serde_json::from_str(&text).ok()
}

fn export_condition_target(value: &Value) -> Option<String> {
    match value {
        Value::String(target) => Some(target.clone()),
        Value::Array(items) => items.iter().find_map(export_condition_target),
        Value::Object(conditions) => {
            for cond in ["bun", "node", "import", "default", "require"] {
                if let Some(found) = conditions.get(cond).and_then(export_condition_target) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn export_target(exports: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(found) = exports.get(*key).and_then(export_condition_target) {
            return Some(found);
        }
    }
    None
}

/// Resolves the server entrypoint for a local source (standalone
/// file, or a directory via package.json exports / conventional
/// `server.*` then `index.*` files).
pub fn resolve_server_entrypoint(source: &Path) -> Option<PathBuf> {
    if source.is_file() {
        return Some(source.to_path_buf());
    }
    if !source.is_dir() {
        return None;
    }
    if let Some(manifest) = read_manifest(source)
        && let Some(exports) = manifest.get("exports")
    {
        // Declared exports are authoritative (upstream Host.resolve
        // tries "./server" before "."): a declared-but-missing
        // target is "not found", never a conventional-file fallback.
        let target = match exports {
            Value::String(text) => Some(text.clone()),
            object => export_target(object, &["./server", "."]),
        };
        let target = target?;
        let path = source.join(target.trim_start_matches("./"));
        return path.is_file().then_some(path);
    }
    for stem in ENTRYPOINT_STEMS {
        for ext in ENTRYPOINT_EXTS {
            let candidate = source.join(format!("{stem}.{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Feature flags for a loaded local plugin (upstream `Features`):
/// server when a server entrypoint loaded, rpc only alongside
/// server (upstream module.ts gates it), tui/gui from sibling
/// entrypoints.
pub fn entrypoint_features(source: &Path, gui: Option<&GuiBundle>, has_server: bool) -> Value {
    let mut features = json!({});
    if has_server {
        features["server"] = json!(true);
    }
    if source.is_dir() {
        if ENTRYPOINT_EXTS
            .iter()
            .any(|ext| source.join(format!("tui.{ext}")).is_file())
        {
            features["tui"] = json!(true);
        }
        if has_server
            && ENTRYPOINT_EXTS
                .iter()
                .any(|ext| source.join(format!("rpc.{ext}")).is_file())
        {
            features["rpc"] = json!(true);
        }
    }
    if gui.is_some() {
        features["gui"] = json!(true);
    }
    features
}

/// Upstream `Host.packageID`: package.json `name`, else the
/// directory's basename.
pub fn package_id_for_dir(dir: &Path) -> String {
    if let Some(name) = read_manifest(dir).and_then(|manifest| {
        manifest
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
    }) && !name.is_empty()
    {
        return name;
    }
    dir.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// Builds a GUI bundle for a `plugin.toml` manifest (upstream
/// revision embeds the full operation incl. options). Returns
/// None when options are not a JSON object (upstream GuiBundle
/// schema rejects the load otherwise; here the GUI part drops).
pub fn make_gui_bundle(
    dir: &Path,
    manifest: &Path,
    plugin_id: &str,
    options: &Value,
    entrypoint_bytes: &[u8],
) -> Option<GuiBundle> {
    if !options.is_object() {
        tracing::warn!(
            target: "stark_js_plugin",
            "ignoring ./gui-experimental for {plugin_id}: plugin options must be a JSON object"
        );
        return None;
    }
    let manifest_bytes = std::fs::read(manifest).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&manifest_bytes, &mut hasher);
    std::hash::Hash::hash(&entrypoint_bytes, &mut hasher);
    std::hash::Hash::hash(&plugin_id, &mut hasher);
    std::hash::Hash::hash(&options.to_string(), &mut hasher);
    Some(GuiBundle {
        directory: dir.to_string_lossy().to_string(),
        manifest: manifest.to_string_lossy().to_string(),
        revision: format!("{:x}", std::hash::Hasher::finish(&hasher)),
        options: options.clone(),
    })
}

/// Resolves a plugin directory's `./gui-experimental` manifest
/// (upstream `Host.resolveGui`): an exports-declared Psychoscript
/// `plugin.toml` target for named packages, else the conventional
/// root `plugin.toml`. Legacy `.cjs`/`.js` GUI bundles are
/// unsupported (upstream warns and drops them).
pub fn find_gui_manifest(dir: &Path) -> Option<PathBuf> {
    let manifest = read_manifest(dir);
    let named = manifest.as_ref().is_some_and(|value| {
        value
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| !name.is_empty())
            && value.get("exports").is_some()
    });
    if named {
        let exports = manifest.as_ref().and_then(|value| value.get("exports"))?;
        let target = export_target(exports, &["./gui-experimental"])?;
        let path = dir.join(target.trim_start_matches("./"));
        if !path.is_file() {
            return None;
        }
        if path.extension().is_some_and(|ext| ext == "toml") {
            return Some(path);
        }
        tracing::warn!(
            target: "stark_js_plugin",
            "ignoring legacy/unsupported ./gui-experimental target {}",
            path.display()
        );
        return None;
    }
    let conventional = dir.join("plugin.toml");
    conventional.is_file().then_some(conventional)
}

fn gui_bundle_for(target: &LocalTarget, plugin_id: &str) -> Option<GuiBundle> {
    let dir = &target.directory;
    let manifest = find_gui_manifest(dir)?;
    let entrypoint_bytes = std::fs::read(&target.entrypoint).unwrap_or_default();
    make_gui_bundle(
        dir,
        &manifest,
        plugin_id,
        &target.options,
        &entrypoint_bytes,
    )
}

// ---------------------------------------------------------------------------
// Module resolution: relative files + `@opencode/*` / `effect` shims
// ---------------------------------------------------------------------------

fn is_shim_specifier(name: &str) -> bool {
    name == "effect" || name.starts_with("effect/") || name.starts_with("@opencode/")
}

fn shim_source(specifier: &str) -> String {
    if specifier == "effect" || specifier.starts_with("effect/") {
        return include_str!("../js/effect_shim.js").to_string();
    }
    if specifier == "@opencode/plugin/effect" || specifier.starts_with("@opencode/plugin/effect/") {
        return "export const Plugin = { define: (definition) => definition };\n\
export function define(definition) { return definition; }\nexport default Plugin;\n"
            .to_string();
    }
    if specifier.starts_with("@opencode/schema/") {
        return "export const Tool = { Error: class ToolError extends Error { constructor(opts) { super((opts && opts.message) || \"tool error\"); this.opts = opts; } } };\n\
export default { Tool };\n"
            .to_string();
    }
    // @opencode/plugin, @opencode/plugin/promise, @opencode/plugin/effect
    "export const Plugin = { define: (definition) => definition };\n\
export function define(definition) { return definition; }\n\
export default Plugin;\n"
        .to_string()
}

fn normalize_path_string(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if path.starts_with('/') {
        format!("/{joined}")
    } else {
        joined
    }
}

struct PluginResolver;

impl Resolver for PluginResolver {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> JsResult<String> {
        if is_shim_specifier(name) {
            return Ok(format!("stark-shim:{name}"));
        }
        if name.starts_with("./") || name.starts_with("../") {
            let base_dir = match base.rsplit_once('/') {
                Some((dir, _)) => dir,
                None => "",
            };
            let joined = normalize_path_string(&format!("{base_dir}/{name}"));
            let mut candidates = vec![joined.clone()];
            for ext in ["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"] {
                candidates.push(format!("{joined}.{ext}"));
            }
            for ext in ["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"] {
                candidates.push(format!("{joined}/index.{ext}"));
            }
            for candidate in candidates {
                if Path::new(&candidate).is_file() {
                    // Windows drive paths keep their colon; QuickJS
                    // module names are opaque strings here.
                    return Ok(candidate.replace('\\', "/"));
                }
            }
            return Ok(joined.replace('\\', "/"));
        }
        Ok(name.replace('\\', "/"))
    }
}

/// Transpiles TypeScript sources (by extension) before the
/// engine sees them; plain JS passes through untouched.
fn maybe_transpile(path: &str, source: String) -> Result<String, String> {
    let is_ts = std::path::Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext, "ts" | "tsx" | "mts" | "cts"));
    if is_ts {
        ts_strip::transpile_ts(&source, std::path::Path::new(path))
    } else {
        Ok(source)
    }
}

struct PluginLoader;

impl Loader for PluginLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> JsResult<Module<'js, rquickjs::module::Declared>> {
        if let Some(specifier) = name.strip_prefix("stark-shim:") {
            Module::declare(ctx.clone(), name, shim_source(specifier))
        } else {
            match std::fs::read_to_string(name) {
                Ok(source) => match maybe_transpile(name, source) {
                    Ok(source) => Module::declare(ctx.clone(), name, source),
                    Err(message) => Err(JsError::new_loading_message(name, message)),
                },
                Err(error) => Err(JsError::new_loading(format!(
                    "Cannot load plugin module {name}: {error}"
                ))),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// JS <-> JSON bridges
// ---------------------------------------------------------------------------

fn json_to_js<'js>(ctx: &Ctx<'js>, value: &Value) -> JsResult<JsValue<'js>> {
    let literal = serde_json::to_string(&value.to_string()).unwrap_or_else(|_| "\"null\"".into());
    ctx.eval(format!("JSON.parse({literal})"))
}

fn js_to_json<'js>(ctx: &Ctx<'js>, value: &JsValue<'js>) -> JsResult<Value> {
    ctx.globals().set("__starkTmp", value.clone())?;
    let text: Option<String> = ctx.eval("JSON.stringify(globalThis.__starkTmp)")?;
    match text {
        Some(text) => Ok(serde_json::from_str(&text).unwrap_or(Value::Null)),
        None => Ok(Value::Null),
    }
}

fn rejected_promise_message(ctx: &Ctx, promise: &Promise) -> String {
    // Extract the JS rejection (message + stack) instead of
    // discarding it behind a generic string.
    match promise.result::<JsValue>() {
        Some(Err(error)) => caught_message(ctx, error),
        _ => "promise rejected".to_string(),
    }
}

fn drain_form_completions(ctx: &Ctx, instance: &PluginInstance) -> JsResult<()> {
    for completion in instance.take_form_completions() {
        instance.remove_pending_form_ask(completion.id);
        let id_literal = serde_json::to_string(&completion.id.to_string())
            .unwrap_or_else(|_| "\"0\"".to_string());
        let json_literal =
            serde_json::to_string(&completion.json).unwrap_or_else(|_| "\"null\"".to_string());
        let script = format!(
            "globalThis.__starkHostResolveFormAsk({id_literal}, {}, {json_literal})",
            if completion.ok { "true" } else { "false" },
        );
        let _: JsValue = ctx.eval(script)?;
    }
    Ok(())
}

fn settle_with(
    ctx: &Ctx,
    promise: &Promise,
    instance: Option<&PluginInstance>,
) -> Result<(), String> {
    loop {
        if let Some(instance) = instance {
            drain_form_completions(ctx, instance).map_err(|error| caught_message(ctx, error))?;
        }
        for _ in 0..100_000 {
            match promise.state() {
                rquickjs::promise::PromiseState::Resolved => return Ok(()),
                rquickjs::promise::PromiseState::Rejected => {
                    return Err(rejected_promise_message(ctx, promise));
                }
                rquickjs::promise::PromiseState::Pending => {}
            }
            if !ctx.execute_pending_job() {
                break;
            }
        }
        match promise.state() {
            rquickjs::promise::PromiseState::Resolved => return Ok(()),
            rquickjs::promise::PromiseState::Rejected => {
                return Err(rejected_promise_message(ctx, promise));
            }
            rquickjs::promise::PromiseState::Pending => {}
        }
        if let Some(instance) = instance
            && instance.has_pending_form_asks()
        {
            // A long-lived form ask resolves from a background task;
            // keep draining completions/jobs until it settles.
            std::thread::sleep(std::time::Duration::from_millis(10));
            continue;
        }
        return Err("plugin promise did not settle".to_string());
    }
}

/// Drains pending microtasks/jobs (sync `setup` bodies may queue
/// `tool.transform` callbacks that must land before snapshotting).
fn drain_jobs(ctx: &Ctx) {
    for _ in 0..100_000 {
        if !ctx.execute_pending_job() {
            break;
        }
    }
}

fn msg_error(ctx: &Ctx, text: &str) -> JsError {
    rquickjs::Exception::throw_message(ctx, text)
}

fn promise_value<'js, T: rquickjs::FromJs<'js>>(promise: &Promise<'js>) -> JsResult<T> {
    match promise.result::<T>() {
        Some(Ok(value)) => Ok(value),
        Some(Err(error)) => Err(error),
        None => Err(JsError::new_from_js_message(
            "Promise",
            "value",
            "promise not settled",
        )),
    }
}

fn caught_message(ctx: &Ctx, error: JsError) -> String {
    use rquickjs::CatchResultExt;
    match Err::<(), JsError>(error).catch(ctx) {
        Err(caught) => caught.to_string(),
        Ok(()) => "plugin failed".to_string(),
    }
}

fn error_text(error: &JsError) -> String {
    let text = error.to_string();
    if text.trim().is_empty() {
        format!("{error:?}")
    } else {
        text
    }
}

// ---------------------------------------------------------------------------
// Prelude: host context construction (tool/storage domains)
// ---------------------------------------------------------------------------

const PRELUDE: &str = r#"
globalThis.__starkToolFns = {};
globalThis.__starkOverrides = {};
globalThis.__starkRemovedForeign = new Set();
globalThis.__starkHooks = { "execute.before": [], "execute.after": [] };
globalThis.__starkActivePromises = {};
globalThis.__starkFormAsks = {};
globalThis.__starkFormError = (error) => {
  const details = error && typeof error === "object" ? error : { message: String(error) };
  const result = new Error(details.message === undefined ? "form error" : String(details.message));
  for (const key of Object.keys(details)) {
    if (key === "message") continue;
    try { result[key] = details[key]; } catch {}
  }
  if (details._tag !== undefined) result._tag = details._tag;
  if (details.id !== undefined) result.id = details.id;
  if (details.field !== undefined) result.field = details.field;
  return result;
};
globalThis.__starkHostResolveFormAsk = (id, ok, json) => {
  const key = String(id);
  const entry = globalThis.__starkFormAsks[key];
  if (!entry) return;
  delete globalThis.__starkFormAsks[key];
  if (ok) {
    entry.resolve(json === undefined ? undefined : JSON.parse(json));
  } else {
    entry.reject(globalThis.__starkFormError(JSON.parse(json)));
  }
};
globalThis.__starkAbortListeners = new Set();
globalThis.__starkAbortDispatched = false;
globalThis.__starkDispatchAbort = () => {
  if (globalThis.__starkAbortDispatched) return;
  globalThis.__starkAbortDispatched = true;
  const listeners = globalThis.__starkAbortListeners;
  globalThis.__starkAbortListeners = new Set();
  for (const listener of Array.from(listeners)) {
    try {
      if (typeof listener === "function") listener({ type: "abort" });
      else if (listener && typeof listener.handleEvent === "function") listener.handleEvent({ type: "abort" });
    } catch {}
  }
};
globalThis.__starkMakeToolContext = (call) => {
  const host = globalThis.__starkHost;
  const abortListeners = new Set();
  globalThis.__starkAbortListeners = abortListeners;
  globalThis.__starkAbortDispatched = false;
  return {
    sessionID: call.sessionID || "",
    agent: call.agent || "",
    messageID: call.messageID || "",
    id: call.id || "",
    codemode: !!call.codemode,
    cwd: call.cwd || "",
    signal: {
      get aborted() { return !!host.aborted(); },
      addEventListener(type, listener) {
        if (type !== "abort" || (typeof listener !== "function" && !(listener && typeof listener.handleEvent === "function"))) return;
        abortListeners.add(listener);
      },
      removeEventListener(type, listener) {
        if (type === "abort") abortListeners.delete(listener);
      },
    },
    progress: async (meta) => {
      const update = meta === undefined || meta === null ? {} : meta;
      await host.progress(JSON.stringify(update));
    },
    tool: {
      call: async (name, input) => {
        const parsed = JSON.parse(
          await host.invokeTool(name, JSON.stringify(input === undefined ? {} : input)),
        );
        if (parsed && parsed.__error !== undefined) throw new Error(String(parsed.__error));
        return parsed;
      },
    },
  };
};
globalThis.__starkCallTool = async (name, input, call) => {
  const fn = globalThis.__starkToolFns[name];
  if (!fn) throw new Error("unknown plugin tool: " + name);
  const result = await fn(input, globalThis.__starkMakeToolContext(call));
  return result === undefined ? {} : result;
};
globalThis.__starkCallOverride = async (id, input, call) => {
  const fn = globalThis.__starkOverrides[id];
  if (!fn) throw new Error("unknown tool override: " + id);
  const result = await fn(input, globalThis.__starkMakeToolContext(call));
  return result === undefined ? {} : result;
};
globalThis.__starkCallHook = async (kind, index, event) => {
  const fn = (globalThis.__starkHooks[kind] || [])[index];
  if (!fn) return event;
  await fn(event);
  return event;
};
globalThis.__starkMakeContext = (options, location) => {
  const host = globalThis.__starkHost;
  const stub = (path) => new Proxy(function () {}, {
    get(_target, prop) {
      if (prop === "then" || typeof prop === "symbol") return undefined;
      return stub(path + "." + String(prop));
    },
    apply() { throw new Error("ctx." + path + " is not available in the Stark JS host yet"); },
  });
  const formCall = (method, payload) => {
    const envelope = JSON.parse(host.formCall(method, JSON.stringify(payload === undefined ? {} : payload)));
    if (!envelope.ok) throw globalThis.__starkFormError(envelope.error);
    return envelope.value;
  };
  const contextCall = (domain, method, payload) => {
    const envelope = JSON.parse(host.contextCall(domain, method, JSON.stringify(payload === undefined ? {} : payload)));
    if (!envelope.ok) throw globalThis.__starkFormError(envelope.error);
    return envelope.value;
  };
  const domain = (name, methods) => new Proxy(methods, {
    get(target, prop) {
      if (prop in target) return target[prop];
      if (prop === "then" || typeof prop === "symbol") return undefined;
      return stub(name)[prop];
    },
  });
  const locationEnvelope = (data) => ({ location, data });
  const ownedForm = (sessionID, formID) => {
    const detail = formCall("get", { id: formID });
    if (!detail || detail.sessionID !== sessionID) {
      throw globalThis.__starkFormError({
        _tag: "Form.NotFoundError",
        id: formID,
        message: "Form not found: " + formID,
      });
    }
    return detail;
  };
  const createPayload = (input) => {
    const value = input || {};
    return {
      id: value.id,
      sessionID: value.sessionID,
      title: value.title,
      metadata: value.metadata,
      fields: value.fields,
    };
  };
  const sessionForm = {
    list: async (input) => {
      const value = input || {};
      return formCall("list", { sessionID: value.sessionID });
    },
    create: async (input) => formCall("create", createPayload(input)),
    get: async (input) => {
      const value = input || {};
      return ownedForm(value.sessionID, value.formID);
    },
    reply: async (input) => {
      const value = input || {};
      ownedForm(value.sessionID, value.formID);
      formCall("reply", { id: value.formID, answer: value.answer });
    },
    cancel: async (input) => {
      const value = input || {};
      ownedForm(value.sessionID, value.formID);
      formCall("cancel", { id: value.formID, message: value.message });
    },
    ask: (input) => {
      const payload = createPayload(input);
      return new Promise((resolve, reject) => {
        let started;
        try {
          started = JSON.parse(host.formAskStart(JSON.stringify(payload)));
        } catch (error) {
          reject(error);
          return;
        }
        if (!started || !started.ok) {
          reject(globalThis.__starkFormError(started && started.error ? started.error : {
            _tag: "ServiceUnavailableError",
            message: "form ask failed",
          }));
          return;
        }
        globalThis.__starkFormAsks[String(started.id)] = { resolve, reject };
      });
    },
  };
  const session = new Proxy({ form: sessionForm }, {
    get(target, prop) {
      if (prop === "form") return target.form;
      if (prop === "then" || typeof prop === "symbol") return undefined;
      return stub("session")[prop];
    },
  });
  const normalizeName = (name) => String(name).replace(/[^a-zA-Z0-9_-]/g, "_");
  const effectiveId = (tool) => {
    const ns = tool.options && tool.options.namespace;
    return ns === undefined || ns === null
      ? normalizeName(tool.name)
      : String(ns).replaceAll(".", "_") + "_" + normalizeName(tool.name);
  };
  const jsonSchemaOf = (value) => {
    if (value && value._tag === "Schema" && typeof globalThis.__starkSchemaToJsonSchema === "function") {
      return globalThis.__starkSchemaToJsonSchema(value);
    }
    return value;
  };
  const metaOf = (tool, id) => JSON.stringify({
    id,
    name: tool.name,
    description: typeof tool.description === "string" ? tool.description : "",
    parameters: jsonSchemaOf(tool.parameters !== undefined ? tool.parameters : (tool.input !== undefined ? tool.input : { type: "object" })),
    output: tool.output !== undefined ? jsonSchemaOf(tool.output) : null,
    options: tool.options !== undefined ? tool.options : null,
  });
  const builtins = () => { try { return JSON.parse(host.builtinTools()); } catch { return []; } };
  const tools = [];
  const transforms = [];
  const editor = {
    list: () => {
      const ownIds = new Set(tools.map((tool) => tool.id));
      return [...builtins().filter((builtin) => !ownIds.has(builtin.id)), ...tools.slice()];
    },
    get: (id) => tools.find((tool) => tool.id === id) || builtins().find((tool) => tool.id === id),
    namespace: (ns) => {
      const record = typeof ns === "string" ? { name: ns } : ns;
      if (!record || typeof record.name !== "string" || record.name.length === 0) return;
      host.namespace(
        JSON.stringify({
          name: record.name,
          description: typeof record.description === "string" ? record.description : "",
        }),
      );
    },
    add: (tool) => {
      if (!tool || typeof tool.name !== "string" || tool.name.length === 0) {
        host.invalidTool("plugin tool registration requires a name");
        return;
      }
      const declaredNs = tool.options && tool.options.namespace;
      if (declaredNs !== undefined && declaredNs !== null) {
        const validNs =
          typeof declaredNs === "string" &&
          declaredNs.split(".").every((segment) => /^[A-Za-z0-9_-]+$/.test(segment));
        if (!validNs) {
          host.invalidTool(tool.name + ": invalid namespace " + JSON.stringify(declaredNs));
          return;
        }
      }
      const id = effectiveId(tool);
      let meta;
      try { meta = metaOf(tool, id); } catch (error) {
        host.invalidTool(id + ": " + String((error && error.message) || error));
        return;
      }
      const entry = { ...tool, id };
      const at = tools.findIndex((candidate) => candidate.id === id);
      if (at >= 0) tools[at] = entry; else tools.push(entry);
      globalThis.__starkToolFns[id] = tool.execute;
      host.registerTool(entry, meta);
    },
    update: (id, update) => {
      const at = tools.findIndex((tool) => tool.id === id);
      if (at < 0) {
        // Foreign tool (builtin or another plugin's): wrap its
        // execute; the draft's initial execute routes through
        // ctx.tool.call so wrappers can invoke the original.
        if (globalThis.__starkRemovedForeign.has(id)) return;
        const builtin = builtins().find((tool) => tool.id === id);
        if (!builtin) return;
        const draft = {
          ...builtin,
          execute: async (input, context) => context.tool.call(id, input),
        };
        update(draft);
        draft.id = id;
        draft.name = builtin.name;
        if (typeof draft.execute !== "function") {
          host.invalidTool(id + ": execute must be a function");
          return;
        }
        let meta;
        try { meta = metaOf(draft, id); } catch (error) {
          host.invalidTool(id + ": " + String((error && error.message) || error));
          return;
        }
        globalThis.__starkOverrides[id] = draft.execute;
        host.registerOverride(id, meta);
        return;
      }
      const original = tools[at];
      let optionsClone;
      try { optionsClone = original.options === undefined ? undefined : JSON.parse(JSON.stringify(original.options)); } catch { optionsClone = original.options; }
      const draft = { ...original, options: optionsClone };
      update(draft);
      draft.id = id;
      draft.name = original.name;
      if (draft.options && original.options) draft.options.namespace = original.options.namespace;
      let meta;
      try { meta = metaOf(draft, id); } catch (error) {
        host.invalidTool(id + ": " + String((error && error.message) || error));
        return;
      }
      tools[at] = draft;
      globalThis.__starkToolFns[id] = draft.execute;
      host.registerTool(draft, meta);
    },
    remove: (id) => {
      const at = tools.findIndex((tool) => tool.id === id);
      if (at >= 0) {
        tools.splice(at, 1);
        delete globalThis.__starkToolFns[id];
        host.removeTool(id);
      } else if (builtins().some((tool) => tool.id === id)) {
        globalThis.__starkRemovedForeign.add(id);
        delete globalThis.__starkOverrides[id];
        host.removeForeign(id);
      }
    },
  };
  const permission = domain("permission", {
    list: async (input) => {
      const value = input || {};
      return contextCall("permission", "list", { sessionID: value.sessionID });
    },
    get: async (input) => {
      const value = input || {};
      return contextCall("permission", "get", { sessionID: value.sessionID, requestID: value.requestID });
    },
    reply: async (input) => {
      const value = input || {};
      contextCall("permission", "reply", {
        sessionID: value.sessionID,
        requestID: value.requestID,
        decision: value.decision,
        message: value.message,
      });
    },
    assert: async (input) => {
      contextCall("permission", "assert", input || {});
    },
    hook: () => {
      throw new Error("ctx.permission.hook is not available in the Stark JS host yet (permission.evaluate hooks are not consulted)");
    },
  });
  const credential = domain("credential", {
    activate: async (input) => {
      const value = input || {};
      contextCall("credential", "activate", { credentialID: value.credentialID });
    },
  });
  const agent = domain("agent", {
    list: async () => locationEnvelope(contextCall("agent", "list", {})),
    get: async (input) => {
      const value = input || {};
      return locationEnvelope(contextCall("agent", "get", { agentID: value.agentID }));
    },
  });
  const model = domain("model", {
    list: async (input) => {
      const value = input || {};
      return locationEnvelope(contextCall("model", "list", { types: value.types }));
    },
    default: async () => {
      const data = contextCall("model", "default", {});
      return locationEnvelope(data === null ? undefined : data);
    },
  });
  const provider = domain("provider", {
    list: async () => locationEnvelope(contextCall("provider", "list", {})),
    get: async (input) => {
      const value = input || {};
      return locationEnvelope(contextCall("provider", "get", { providerID: value.providerID }));
    },
  });
  const mcp = domain("mcp", {
    list: async () => locationEnvelope(contextCall("mcp", "list", {})),
  });
  const reference = domain("reference", {
    list: async () => locationEnvelope(contextCall("reference", "list", {})),
  });
  const skill = domain("skill", {
    list: async (input) => {
      const value = input || {};
      const directory =
        value.location && typeof value.location.directory === "string" && value.location.directory.length > 0
          ? value.location.directory
          : location.directory;
      return { location, data: JSON.parse(host.skillList(String(directory))) };
    },
  });
  const ctx = {
    app: JSON.parse(host.appInfo()),
    location,
    options: options || {},
    tool: {
      transform: (callback) => {
        transforms.push(callback);
        return Promise.resolve().then(() => callback(editor));
      },
      reload: async () => {
        const previousToolFns = { ...globalThis.__starkToolFns };
        const previousOverrides = { ...globalThis.__starkOverrides };
        const previousRemoved = Array.from(globalThis.__starkRemovedForeign);
        const previousTools = tools.slice();
        host.reloadBegin();
        try {
          tools.length = 0;
          for (const key of Object.keys(globalThis.__starkToolFns)) delete globalThis.__starkToolFns[key];
          for (const key of Object.keys(globalThis.__starkOverrides)) delete globalThis.__starkOverrides[key];
          globalThis.__starkRemovedForeign.clear();
          for (const callback of transforms.slice()) {
            await Promise.resolve().then(() => callback(editor));
          }
          host.reloadApply();
        } catch (error) {
          tools.length = 0;
          tools.push(...previousTools);
          for (const key of Object.keys(globalThis.__starkToolFns)) delete globalThis.__starkToolFns[key];
          Object.assign(globalThis.__starkToolFns, previousToolFns);
          for (const key of Object.keys(globalThis.__starkOverrides)) delete globalThis.__starkOverrides[key];
          Object.assign(globalThis.__starkOverrides, previousOverrides);
          globalThis.__starkRemovedForeign.clear();
          for (const id of previousRemoved) globalThis.__starkRemovedForeign.add(id);
          try { host.reloadAbort(); } catch {}
          throw error;
        }
      },
      list: async () => editor.list(),
      hook: (name, callback) => {
        (globalThis.__starkHooks[name] ||= []).push(callback);
        host.hook(name);
        return Promise.resolve();
      },
    },
    storage: {
      get: async (key) => { const text = host.storageGet(key); return text == null ? undefined : JSON.parse(text); },
      set: async (key, value) => { host.storageSet(key, JSON.stringify(value === undefined ? null : value)); },
      remove: async (key) => { host.storageRemove(key); },
      scan: async (opts) => JSON.parse(host.storageScan(JSON.stringify(opts || {}))),
    },
    plugin: { list: async () => ({ location, data: JSON.parse(host.pluginList()) }) },
    event: stub("event"),
    agent,
    command: stub("command"),
    session,
    model,
    provider,
    mcp,
    permission,
    shell: stub("shell"),
    skill,
    reference,
    rpc: stub("rpc"),
    worktree: stub("worktree"),
    vcs: stub("vcs"),
    websearch: stub("websearch"),
    integration: stub("integration"),
    aisdk: stub("aisdk"),
    credential,
    experimental: stub("experimental"),
    generate: stub("generate"),
  };
  return ctx;
};
"#;

// ---------------------------------------------------------------------------
// Instance execution
// ---------------------------------------------------------------------------

fn sanitize_storage_name(id: &str) -> String {
    id.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn load_storage_file(path: &Path) -> BTreeMap<String, Value> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    match serde_json::from_str::<BTreeMap<String, Value>>(&text) {
        Ok(map) => map,
        Err(error) => {
            // Preserve the corrupt file for inspection instead of
            // silently wiping plugin storage.
            let corrupt = path.with_extension("json.corrupt");
            let _ = std::fs::rename(path, &corrupt);
            tracing::warn!(
                target: "stark_js_plugin",
                "plugin storage {path:?} was corrupt ({error}); moved to {corrupt:?}"
            );
            BTreeMap::new()
        }
    }
}

fn storage_file_name(source_key: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    source_key.hash(&mut hasher);
    // Hash suffix keeps distinct source paths from colliding after
    // sanitization (`a/b.js` vs `a_b.js`).
    format!(
        "{}_{:x}.json",
        sanitize_storage_name(source_key),
        hasher.finish()
    )
}

fn persist_storage(storage: &Arc<Mutex<BTreeMap<String, Value>>>, file: &Path) {
    let text = {
        let guard = storage
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        serde_json::to_string(&*guard).unwrap_or_else(|_| "{}".to_string())
    };
    if let Some(parent) = file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = file.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, file);
    }
}

impl PluginInstance {
    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, InstanceState>, String> {
        // Bounded acquisition: a same-instance nested call made
        // from a dispatch the outer JS call is waiting on would
        // otherwise deadlock forever (the outer thread holds the
        // state lock across the whole settle pump). Nested
        // re-entry is rejected with an error after the budget
        // instead of wedging the instance.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match self.state.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(std::sync::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(
                            "plugin execution timed out (possible re-entrant call)".to_string()
                        );
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                    return Ok(poisoned.into_inner());
                }
            }
        }
    }

    fn take_form_completions(&self) -> Vec<FormAskCompletion> {
        std::mem::take(
            &mut *self
                .form_completions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    fn remove_pending_form_ask(&self, id: u64) {
        self.form_pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&id);
    }

    fn has_pending_form_asks(&self) -> bool {
        !self
            .form_pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty()
    }

    fn cancel_pending_form_asks(&self) {
        let pending = self
            .form_pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for ask in pending.values() {
            ask.cancel.cancel();
        }
    }

    fn cancel_pending_form_asks_for_call(&self, call_id: u64) {
        let pending = self
            .form_pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for ask in pending.values() {
            if ask.call_id == Some(call_id) {
                ask.cancel.cancel();
            }
        }
    }

    fn finish_form_ask(&self, id: u64, result: Result<Value, FormBridgeError>) {
        let completion = match result {
            Ok(value) => FormAskCompletion {
                id,
                ok: true,
                json: serde_json::to_string(&value).unwrap_or_else(|_| "null".to_string()),
            },
            Err(error) => FormAskCompletion {
                id,
                ok: false,
                json: serde_json::to_string(&error.to_json()).unwrap_or_else(|_| "{}".to_string()),
            },
        };
        let mut completions = self
            .form_completions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        completions.push(completion);
        self.form_completion_signal.notify_all();
    }

    fn wait_for_form_progress(&self, timeout: std::time::Duration) {
        let completions = self
            .form_completions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !completions.is_empty() {
            return;
        }
        let _ = self
            .form_completion_signal
            .wait_timeout(completions, timeout);
    }

    fn current_env(&self) -> Option<stark_tools::DynamicCallEnv> {
        self.call_env_stack
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .last()
            .cloned()
    }

    fn push_call_env(&self, env: stark_tools::DynamicCallEnv) {
        self.call_env_stack
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(env);
    }

    fn pop_call_env(&self) {
        self.call_env_stack
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop();
    }

    fn call_promise(
        &self,
        build: impl for<'js> FnOnce(&Ctx<'js>) -> JsResult<Promise<'js>>,
    ) -> Result<Value, String> {
        let current_thread = std::thread::current().id();
        {
            let active = self
                .active_thread
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if *active == Some(current_thread) {
                return Err("re-entrant plugin execution".to_string());
            }
        }
        let call_id = self.next_call_id.fetch_add(1, Ordering::SeqCst) + 1;
        let result = self.call_promise_pump(call_id, current_thread, build);
        if result.is_err() {
            self.cancel_pending_form_asks_for_call(call_id);
        }
        result
    }

    fn call_promise_pump(
        &self,
        call_id: u64,
        current_thread: std::thread::ThreadId,
        build: impl for<'js> FnOnce(&Ctx<'js>) -> JsResult<Promise<'js>>,
    ) -> Result<Value, String> {
        enum PumpOutcome {
            Resolved(Value),
            Rejected(String),
            Pending,
        }
        let mut build = Some(build);
        let mut first = true;
        let mut abort_event_sent = false;
        let key = serde_json::to_string(&call_id.to_string()).unwrap_or_else(|_| "\"0\"".into());
        loop {
            // Cooperative cancellation checkpoint: each pump iteration
            // observes the call's token. The first observation dispatches
            // the JS `abort` event once and cancels any pending C5 form
            // asks owned by this call; tools still have to settle their
            // pending promise at a JS await/yield point.
            let cancelled = self
                .current_env()
                .is_some_and(|env| env.cancel.is_cancelled());
            let dispatch_abort = if cancelled && !abort_event_sent {
                abort_event_sent = true;
                self.cancel_pending_form_asks_for_call(call_id);
                true
            } else {
                false
            };
            let state = self.lock_state()?;
            {
                let mut active = self
                    .active_thread
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if *active == Some(current_thread) {
                    return Err("re-entrant plugin execution".to_string());
                }
                *active = Some(current_thread);
            }
            let previous_call = ACTIVE_FORM_CALL.with(|cell| cell.replace(Some(call_id)));
            let step = state.context.with(|ctx| -> Result<PumpOutcome, String> {
                let mut attempt = || -> JsResult<PumpOutcome> {
                    if first {
                        let promise = (build.take().expect("build closure"))(&ctx)?;
                        ctx.globals().set("__starkPumpPromise", promise)?;
                        let _: JsValue = ctx.eval(format!(
                            "globalThis.__starkActivePromises[{key}] = globalThis.__starkPumpPromise; delete globalThis.__starkPumpPromise;"
                        ))?;
                    }
                    if dispatch_abort {
                        let _: JsValue = ctx.eval("globalThis.__starkDispatchAbort()")?;
                    }
                    drain_form_completions(&ctx, self)?;
                    for _ in 0..100_000 {
                        if !ctx.execute_pending_job() {
                            break;
                        }
                    }
                    let promise: Promise =
                        ctx.eval(format!("globalThis.__starkActivePromises[{key}]"))?;
                    match promise.state() {
                        rquickjs::promise::PromiseState::Resolved => {
                            let value: JsValue = promise_value(&promise)?;
                            let json = js_to_json(&ctx, &value)?;
                            let _: JsValue = ctx.eval(format!(
                                "delete globalThis.__starkActivePromises[{key}]"
                            ))?;
                            Ok(PumpOutcome::Resolved(json))
                        }
                        rquickjs::promise::PromiseState::Rejected => {
                            let message = rejected_promise_message(&ctx, &promise);
                            let _: JsValue = ctx.eval(format!(
                                "delete globalThis.__starkActivePromises[{key}]"
                            ))?;
                            Ok(PumpOutcome::Rejected(message))
                        }
                        rquickjs::promise::PromiseState::Pending => {
                            if !self.has_pending_form_asks() {
                                let _: JsValue = ctx.eval(format!(
                                    "delete globalThis.__starkActivePromises[{key}]"
                                ))?;
                                Ok(PumpOutcome::Rejected(
                                    "plugin promise did not settle".to_string(),
                                ))
                            } else {
                                Ok(PumpOutcome::Pending)
                            }
                        }
                    }
                };
                match attempt() {
                    Ok(outcome) => Ok(outcome),
                    Err(error) => Err(caught_message(&ctx, error)),
                }
            });
            ACTIVE_FORM_CALL.with(|cell| cell.set(previous_call));
            *self
                .active_thread
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
            drop(state);
            first = false;
            match step {
                Ok(PumpOutcome::Resolved(value)) => return Ok(value),
                Ok(PumpOutcome::Rejected(error)) => return Err(error),
                Ok(PumpOutcome::Pending) => {
                    // Release the JS state lock between pump iterations
                    // so a long-lived `form.ask` does not block other
                    // callers of the plugin.
                    self.wait_for_form_progress(std::time::Duration::from_millis(10));
                }
                Err(error) => return Err(error),
            }
        }
    }

    pub fn call_tool(&self, name: &str, input: Value, call: Value) -> Result<Value, String> {
        self.call_tool_with_env(name, input, call, stark_tools::DynamicCallEnv::default())
    }

    pub fn call_tool_with_env(
        &self,
        name: &str,
        input: Value,
        call: Value,
        env: stark_tools::DynamicCallEnv,
    ) -> Result<Value, String> {
        self.push_call_env(env);
        let name = name.to_string();
        let result = self.call_promise(move |ctx| {
            ctx.globals().set("__starkArgs", json_to_js(ctx, &input)?)?;
            ctx.globals().set("__starkCall", json_to_js(ctx, &call)?)?;
            ctx.eval(format!(
                "__starkCallTool({}, globalThis.__starkArgs, globalThis.__starkCall)",
                serde_json::to_string(&name).unwrap_or_else(|_| "\"\"".into())
            ))
        });
        self.pop_call_env();
        result
    }

    pub fn call_override(
        &self,
        id: &str,
        input: Value,
        call: Value,
        original: stark_tools::OverrideCall,
    ) -> Result<Value, String> {
        self.call_override_with_env(
            id,
            input,
            call,
            original,
            stark_tools::DynamicCallEnv::default(),
        )
    }

    pub fn call_override_with_env(
        &self,
        id: &str,
        input: Value,
        call: Value,
        original: stark_tools::OverrideCall,
        env: stark_tools::DynamicCallEnv,
    ) -> Result<Value, String> {
        self.override_call_stack
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(original.clone());
        self.push_call_env(env);
        let id = id.to_string();
        let result = self.call_promise(move |ctx| {
            ctx.globals().set("__starkArgs", json_to_js(ctx, &input)?)?;
            ctx.globals().set("__starkCall", json_to_js(ctx, &call)?)?;
            ctx.eval(format!(
                "__starkCallOverride({}, globalThis.__starkArgs, globalThis.__starkCall)",
                serde_json::to_string(&id).unwrap_or_else(|_| "\"\"".into())
            ))
        });
        self.pop_call_env();
        self.override_call_stack
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|candidate| {
                !std::sync::Arc::ptr_eq(candidate, &original as &stark_tools::OverrideCall)
            });
        result
    }

    pub fn call_hook(&self, kind: &str, index: usize, event: Value) -> Result<Value, String> {
        let kind = kind.to_string();
        self.call_promise(move |ctx| {
            ctx.globals()
                .set("__starkEvent", json_to_js(ctx, &event)?)?;
            ctx.eval(format!(
                "__starkCallHook({}, {index}, globalThis.__starkEvent)",
                serde_json::to_string(&kind).unwrap_or_else(|_| "\"\"".into())
            ))
        })
    }
}

// ---------------------------------------------------------------------------
// Loading + activation
// ---------------------------------------------------------------------------

fn parameters_or_open(value: &Value) -> Value {
    // Effect Schema values are converted to JSON Schema in JS before
    // stringify; if a raw Schema object still reaches us (`_tag:
    // "Schema"`), fail safe to the open object shape rather than
    // exposing its internal fields.
    if value.get("_tag").and_then(Value::as_str) == Some("Schema") {
        return json!({"type": "object"});
    }
    let looks_like_schema = value.get("type").is_some()
        || value.get("properties").is_some()
        || value.get("required").is_some()
        || value.get("items").is_some()
        || value.get("enum").is_some()
        || value.get("additionalProperties").is_some()
        || value.get("$schema").is_some()
        || value.get("anyOf").is_some()
        || value.get("oneOf").is_some()
        || value.get("allOf").is_some();
    if looks_like_schema {
        // Empty schemas (e.g. converted `Schema.Unknown`) accept
        // anything; expose the conventional open object shape.
        if value.as_object().is_some_and(|object| object.is_empty()) {
            json!({"type": "object"})
        } else {
            value.clone()
        }
    } else {
        json!({"type": "object"})
    }
}

/// Loads and activates one local plugin: evaluates its entrypoint,
/// runs `setup(ctx)`, registers its tools/hooks with `stark-tools`.
/// Returns the loaded plugin id on success.
pub fn load_local(target: &LocalTarget) -> Result<LoadedPlugin, String> {
    let collected = Arc::new(Mutex::new(Collected::default()));
    let storage_file = target
        .storage_dir
        .join(storage_file_name(&target.source_key));
    let storage: Arc<Mutex<BTreeMap<String, Value>>> =
        Arc::new(Mutex::new(load_storage_file(&storage_file)));

    let runtime = Runtime::new().map_err(|error| error_text(&error))?;
    // QuickJS measures stack usage from the first-entry stack base;
    // entering JS from deep async Rust call chains (hooks wrapping
    // other plugins' calls) can otherwise spuriously trip the
    // default limit. 32 MiB mirrors embedder practice for
    // plugin hosts; plugin JS recursion depth is bounded by the
    // host thread's real stack in release builds.
    runtime.set_max_stack_size(32 * 1024 * 1024);
    runtime.set_loader(PluginResolver, PluginLoader);
    let context = rquickjs::Context::full(&runtime).map_err(|error| error_text(&error))?;
    let instance = Arc::new(PluginInstance {
        state: Mutex::new(InstanceState {
            context: context.clone(),
        }),
        override_call_stack: Mutex::new(Vec::new()),
        call_env_stack: Mutex::new(Vec::new()),
        collected: collected.clone(),
        activated: AtomicBool::new(false),
        reload_backup: Mutex::new(None),
        plugin_id: Mutex::new(None),
        active_thread: Mutex::new(None),
        next_call_id: AtomicU64::new(0),
        next_form_ask_id: AtomicU64::new(0),
        form_pending: Mutex::new(HashMap::new()),
        form_completions: Mutex::new(Vec::new()),
        form_completion_signal: Condvar::new(),
    });

    let (plugin_id, gui) = {
        let state = instance
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let outcome = state
            .context
            .with(|ctx| -> Result<(String, Option<GuiBundle>), String> {
                let attempt = || -> JsResult<(String, Option<GuiBundle>)> {
                    install_host(
                        ctx.clone(),
                        &collected,
                        &storage,
                        &storage_file,
                        &instance,
                        Path::new(&target.location_directory),
                    )?;
                    let _: JsValue = ctx.eval(PRELUDE)?;
                    let module_name = target.entrypoint.to_string_lossy().replace('\\', "/");
                    let module_source = std::fs::read_to_string(&target.entrypoint)
                        .map_err(|io| msg_error(&ctx, &io.to_string()))?;
                    let module_source = maybe_transpile(&module_name, module_source)
                        .map_err(|message| msg_error(&ctx, &message))?;
                    let declared =
                        Module::declare(ctx.clone(), module_name.as_str(), module_source)?;
                    let (module, promise) = declared.eval()?;
                    settle_with(&ctx, &promise, Some(&instance))
                        .map_err(|message| msg_error(&ctx, &message))?;
                    let namespace: Object = module.namespace()?;
                    let default: Object = namespace
                        .get("default")
                        .map_err(|_| msg_error(&ctx, MODULE_SHAPE_ERROR))?;
                    let id: String = default
                        .get("id")
                        .map_err(|_| msg_error(&ctx, MODULE_SHAPE_ERROR))?;
                    if id.is_empty() {
                        return Err(msg_error(&ctx, MODULE_SHAPE_ERROR));
                    }
                    let make_context: Function = ctx.globals().get("__starkMakeContext")?;
                    let location = json!({
                        "directory": target.location_directory,
                        "project": {
                            "id": "stark-harness",
                            "directory": target.location_directory,
                            "canonical": target.location_directory,
                        },
                    });
                    let plugin_context: JsValue = make_context.call((
                        json_to_js(&ctx, &target.options)?,
                        json_to_js(&ctx, &location)?,
                    ))?;
                    // Upstream's module union prefers `effect` when both are present.
                    if let Ok(effect_fn) = default.get::<_, Function>("effect") {
                        let effect_result: JsValue = effect_fn.call((plugin_context,))?;
                        let run: Function = ctx.globals().get("__starkRunMaybeEffect")?;
                        let promise: Promise = run.call((effect_result,))?;
                        settle_with(&ctx, &promise, Some(&instance))
                            .map_err(|message| msg_error(&ctx, &message))?;
                    } else {
                        let setup: Option<Function> = default.get("setup")?;
                        let Some(setup) = setup else {
                            return Err(msg_error(&ctx, MODULE_SHAPE_ERROR));
                        };
                        let setup_result: JsValue = setup.call((plugin_context,))?;
                        if setup_result.is_function() {
                            // Upstream runs a function return as the plugin's
                            // cleanup on unload; keep it reachable by name.
                            ctx.globals().set("__starkCleanup", setup_result)?;
                        } else if let Some(promise) = setup_result.into_promise() {
                            settle_with(&ctx, &promise, Some(&instance))
                                .map_err(|message| msg_error(&ctx, &message))?;
                        }
                    }
                    // A sync setup may queue tool.transform callbacks as
                    // microtasks; drain them before snapshotting tools.
                    drain_jobs(&ctx);
                    Ok((id.clone(), gui_bundle_for(target, &id)))
                };
                match attempt() {
                    Ok(value) => Ok(value),
                    Err(error) => Err(caught_message(&ctx, error)),
                }
            });
        outcome?
    };

    *instance
        .plugin_id
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(plugin_id.clone());
    let snapshot = collected
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let defs = build_dynamic_defs(&plugin_id, &instance, &snapshot.tools);

    Ok(LoadedPlugin {
        id: plugin_id.clone(),
        source_key: target.source_key.clone(),
        options: target.options.clone(),
        gui: gui.clone(),
        instance: instance.clone(),
        defs,
    })
}

/// Builds the dynamic-tool definitions for a plugin's collected
/// registrations, wiring each handler to the instance with its call env.
fn build_dynamic_defs(
    plugin_id: &str,
    instance: &Arc<PluginInstance>,
    tools: &[CollectedTool],
) -> Vec<stark_tools::DynamicToolDef> {
    let mut defs = Vec::new();
    for tool in tools {
        let tool_instance = instance.clone();
        let tool_name = tool.id.clone();
        defs.push(stark_tools::DynamicToolDef {
            name: tool.id.clone(),
            description: tool.description.clone(),
            parameters: tool.parameters.clone(),
            plugin_id: plugin_id.to_string(),
            codemode: tool.codemode,
            permission: tool.permission.clone(),
            output_schema: tool.output_schema.clone(),
            namespace: tool.namespace.clone(),
            handler: Arc::new(move |input, call, env| {
                let tool_instance = tool_instance.clone();
                let tool_name = tool_name.clone();
                Box::pin(async move {
                    // JS execution is synchronous CPU work; keep it
                    // off the async executor's worker threads.
                    match tokio::task::spawn_blocking(move || {
                        tool_instance.call_tool_with_env(&tool_name, input, call, env)
                    })
                    .await
                    {
                        Ok(result) => result,
                        Err(error) => Err(format!("plugin tool task failed: {error}")),
                    }
                })
            }),
        });
    }
    defs
}

fn hook_handlers(
    kind: &'static str,
    count: usize,
    instance: &Arc<PluginInstance>,
    plugin_id: &str,
) -> Vec<(String, stark_tools::DynamicHookHandler)> {
    (0..count)
        .map(|index| {
            let hook_instance = instance.clone();
            (
                plugin_id.to_string(),
                Arc::new(move |event: Value| {
                    let hook_instance = hook_instance.clone();
                    Box::pin(async move {
                        match tokio::task::spawn_blocking(move || {
                            hook_instance.call_hook(kind, index, event)
                        })
                        .await
                        {
                            Ok(result) => result,
                            Err(error) => Err(format!("plugin hook task failed: {error}")),
                        }
                    }) as stark_tools::DynamicToolFuture
                }) as stark_tools::DynamicHookHandler,
            )
        })
        .collect()
}

/// Registers a loaded plugin's tools/hooks into the dynamic
/// registry. Callers must run their duplicate-id check first.
pub fn activate(plugin: &LoadedPlugin) {
    plugin.instance.activated.store(true, Ordering::SeqCst);
    if let Err(message) = apply_registrations(&plugin.instance) {
        tracing::warn!(
            target: "stark_js_plugin",
            "failed to register plugin {}: {message}",
            plugin.id
        );
    }
}

/// Applies the instance's current collected registrations to
/// `stark-tools` (used by `activate` and by runtime `tool.reload`).
fn apply_registrations(instance: &Arc<PluginInstance>) -> Result<(), String> {
    let plugin_id = instance
        .plugin_id
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .ok_or_else(|| "plugin id is not set yet".to_string())?;
    let snapshot = instance
        .collected
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let defs = build_dynamic_defs(&plugin_id, instance, &snapshot.tools);
    stark_tools::register_plugin_tools(
        &plugin_id,
        defs,
        hook_handlers(
            "execute.before",
            snapshot.before_hooks,
            instance,
            &plugin_id,
        ),
        hook_handlers("execute.after", snapshot.after_hooks, instance, &plugin_id),
    );
    // Registered after register_plugin_tools, which clears the
    // plugin's previous overrides/removals on (re)activation.
    for (tool_name, meta) in &snapshot.overrides {
        let override_instance = instance.clone();
        let override_name = tool_name.clone();
        stark_tools::register_tool_override(
            tool_name,
            &plugin_id,
            meta.clone(),
            Arc::new(move |input, call, original, env| {
                let override_instance = override_instance.clone();
                let override_name = override_name.clone();
                Box::pin(async move {
                    match tokio::task::spawn_blocking(move || {
                        override_instance.call_override_with_env(
                            &override_name,
                            input,
                            call,
                            original,
                            env,
                        )
                    })
                    .await
                    {
                        Ok(result) => result,
                        Err(error) => Err(format!("override task failed: {error}")),
                    }
                })
            }),
        );
    }
    for tool_name in &snapshot.removed {
        stark_tools::register_removed_tool(tool_name, &plugin_id);
    }
    for (namespace, description) in &snapshot.namespaces {
        stark_tools::register_tool_namespace(namespace, description, &plugin_id);
    }
    Ok(())
}

impl PluginInstance {
    /// Runs the plugin's setup cleanup (if it returned one), best
    /// effort — cleanup failures are logged, never propagated.
    pub fn run_cleanup(&self) {
        self.cancel_pending_form_asks();
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.context.with(|ctx| {
            if let Ok(promise) = ctx.eval::<Promise, _>(
                "Promise.resolve().then(async () => { const f = globalThis.__starkCleanup; if (typeof f === \"function\") await f(); if (typeof globalThis.__starkDisposeEffects === \"function\") await globalThis.__starkDisposeEffects(); })",
            ) {
                // The promise may reject; settle's error is ignored
                // (cleanup is best-effort) but jobs are pumped.
                let _ = settle_with(&ctx, &promise, Some(self));
            }
        });
    }
}

const MODULE_SHAPE_ERROR: &str =
    "Plugin must export a default definition with an id and an effect or setup function.";

fn form_unavailable_error() -> FormBridgeError {
    FormBridgeError::new(
        "ServiceUnavailableError",
        "Form service is not available in the Stark JS host",
    )
}

fn form_payload_id(payload: &Value) -> Result<String, FormBridgeError> {
    payload
        .get("id")
        .or_else(|| payload.get("formID"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            FormBridgeError::new("InvalidRequestError", "form id must be a non-empty string")
                .with_field("id")
        })
}

fn run_form_call(
    bridge: Arc<dyn FormBridge>,
    method: String,
    payload: Value,
) -> Result<Value, FormBridgeError> {
    let future = async move {
        match method.as_str() {
            "list" => {
                let session_id = match payload.get("sessionID") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(session_id)) => Some(session_id.clone()),
                    Some(_) => {
                        return Err(FormBridgeError::new(
                            "InvalidRequestError",
                            "sessionID must be a string",
                        )
                        .with_field("sessionID"));
                    }
                };
                bridge.list(session_id.as_deref()).await
            }
            "create" => bridge.create(payload.clone()).await,
            "get" => {
                let id = form_payload_id(&payload)?;
                bridge.get(&id).await
            }
            "state" => {
                let id = form_payload_id(&payload)?;
                bridge.state(&id).await
            }
            "reply" => {
                let id = form_payload_id(&payload)?;
                let answer = payload.get("answer").cloned().unwrap_or(Value::Null);
                bridge.reply(&id, answer).await
            }
            "cancel" => {
                let id = form_payload_id(&payload)?;
                let message = payload
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                bridge.cancel(&id, message.as_deref()).await
            }
            other => Err(FormBridgeError::new(
                "InvalidRequestError",
                format!("unknown form method: {other}"),
            )),
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => handle.block_on(future),
        Err(_) => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("throwaway runtime for form.call");
            runtime.block_on(future)
        }
    }
}

fn form_call_envelope(result: Result<Value, FormBridgeError>) -> String {
    let envelope = match result {
        Ok(value) => json!({"ok": true, "value": value}),
        Err(error) => json!({"ok": false, "error": error.to_json()}),
    };
    serde_json::to_string(&envelope).unwrap_or_else(|_| {
        "{\"ok\":false,\"error\":{\"_tag\":\"InvalidRequestError\",\"message\":\"form bridge serialization failed\"}}"
            .to_string()
    })
}

fn run_context_call(
    bridge: Arc<dyn ContextBridge>,
    domain: String,
    method: String,
    payload: Value,
    cancel: CancellationToken,
) -> Result<Value, FormBridgeError> {
    let future = async move { bridge.call(&domain, &method, payload, cancel).await };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => handle.block_on(future),
        Err(_) => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("throwaway runtime for context.call");
            runtime.block_on(future)
        }
    }
}

fn skill_roots(workspace: &Path, harness_root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![
        workspace.join(".agents").join("skills"),
        harness_root.join(".agents").join("skills"),
        harness_root.join(".deep_agents").join("skills"),
    ];
    roots.sort();
    roots.dedup();
    roots
}

fn strip_frontmatter(text: &str) -> String {
    let mut lines = text.lines();
    match lines.next() {
        Some(first) if first.trim() == "---" => {}
        _ => return text.to_string(),
    }
    for line in lines.by_ref() {
        if line.trim() == "---" {
            return lines.collect::<Vec<_>>().join("\n");
        }
    }
    text.to_string()
}

fn find_skill_file(
    workspace: &Path,
    harness_root: &Path,
    skill_id: &str,
) -> Option<(PathBuf, String)> {
    for root in skill_roots(workspace, harness_root) {
        let direct = root.join(skill_id).join("SKILL.md");
        if direct.is_file()
            && let Ok(text) = std::fs::read_to_string(&direct)
        {
            return Some((direct, text));
        }
        let Ok(dir) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in dir.flatten() {
            let path = entry.path().join("SKILL.md");
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let name = text
                .lines()
                .find_map(|line| line.trim().strip_prefix("name:"))
                .map(|value| value.trim().to_string());
            if name
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(skill_id))
            {
                return Some((path, text));
            }
        }
    }
    None
}

fn skill_list_data(workspace: &Path, harness_root: &Path) -> Vec<Value> {
    let summaries = stark_tools::skill_summaries(workspace, harness_root, None);
    summaries
        .into_iter()
        .map(|summary| {
            let (path, content) = match find_skill_file(workspace, harness_root, &summary.id) {
                Some((path, text)) => (
                    path.to_string_lossy().replace('\\', "/"),
                    strip_frontmatter(&text).trim().to_string(),
                ),
                None => (String::new(), String::new()),
            };
            let mut info = json!({
                "id": summary.id,
                "name": summary.name,
                "path": path,
                "content": content,
            });
            if !summary.description.is_empty() {
                info["description"] = json!(summary.description);
            }
            info
        })
        .collect()
}

async fn run_form_ask(
    instance: Arc<PluginInstance>,
    id: u64,
    bridge: Arc<dyn FormBridge>,
    input: Value,
    cancel: CancellationToken,
) {
    let result = bridge.ask(input, cancel).await;
    instance.finish_form_ask(id, result);
}

fn install_host<'js>(
    ctx: Ctx<'js>,
    collected: &Arc<Mutex<Collected>>,
    storage: &Arc<Mutex<BTreeMap<String, Value>>>,
    storage_file: &Path,
    instance: &Arc<PluginInstance>,
    location_directory: &Path,
) -> JsResult<()> {
    let host_obj = Object::new(ctx.clone())?;
    {
        let collected = collected.clone();
        host_obj.set(
            "registerTool",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx, _tool: Object, meta: String| -> JsResult<()> {
                    let parsed: Value = serde_json::from_str(&meta)
                        .map_err(|_| msg_error(&ctx, "invalid tool metadata"))?;
                    let parameters = parsed
                        .get("parameters")
                        .map(parameters_or_open)
                        .unwrap_or_else(|| json!({"type": "object"}));
                    let options = parsed.get("options");
                    let tool = CollectedTool {
                        id: parsed["id"].as_str().unwrap_or_default().to_string(),
                        description: parsed["description"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                        parameters,
                        codemode: options.and_then(|value| value.get("codemode"))
                            != Some(&Value::Bool(false)),
                        permission: options
                            .and_then(|value| value.get("permission"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        output_schema: parsed
                            .get("output")
                            .filter(|value| !value.is_null())
                            .map(parameters_or_open),
                        namespace: options
                            .and_then(|value| value.get("namespace"))
                            .and_then(Value::as_str)
                            .filter(|ns| {
                                !ns.is_empty()
                                    && ns.split('.').all(|segment| {
                                        !segment.is_empty()
                                            && segment.chars().all(|ch| {
                                                ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
                                            })
                                    })
                            })
                            .map(str::to_string),
                    };
                    if tool.id.is_empty() {
                        return Err(msg_error(&ctx, "plugin tool registration requires a name"));
                    }
                    let mut guard = collected
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(existing) = guard
                        .tools
                        .iter_mut()
                        .find(|existing| existing.id == tool.id)
                    {
                        *existing = tool;
                    } else {
                        guard.tools.push(tool);
                    }
                    Ok(())
                },
            )?,
        )?;
    }
    {
        let collected = collected.clone();
        host_obj.set(
            "removeTool",
            Function::new(ctx.clone(), move |id: String| -> JsResult<()> {
                collected
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .tools
                    .retain(|tool| tool.id != id);
                Ok(())
            })?,
        )?;
    }
    {
        let collected = collected.clone();
        host_obj.set(
            "hook",
            Function::new(ctx.clone(), move |kind: String| -> JsResult<()> {
                let mut guard = collected
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match kind.as_str() {
                    "execute.before" => guard.before_hooks += 1,
                    "execute.after" => guard.after_hooks += 1,
                    _ => {}
                }
                Ok(())
            })?,
        )?;
    }
    {
        let storage = storage.clone();
        host_obj.set(
            "storageGet",
            Function::new(
                ctx.clone(),
                move |key: String| -> JsResult<Option<String>> {
                    let guard = storage
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    Ok(guard.get(&key).map(|value| {
                        serde_json::to_string(value).unwrap_or_else(|_| "null".into())
                    }))
                },
            )?,
        )?;
    }
    {
        let storage = storage.clone();
        let storage_file = storage_file.to_path_buf();
        host_obj.set(
            "storageSet",
            Function::new(
                ctx.clone(),
                // NOTE: never capture a `Ctx` in a JS callback's
                // userdata — it cycles Context -> global -> function
                // -> userdata -> Ctx and the context can never be
                // freed (JS_FreeRuntime gc-list assert on drop).
                move |key: String, value_text: String| -> JsResult<()> {
                    let value: Value = serde_json::from_str(&value_text).map_err(|_| {
                        JsError::new_from_js_message(
                            "string",
                            "value",
                            "storage value must be JSON",
                        )
                    })?;
                    {
                        let mut guard = storage
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        guard.insert(key, value);
                    }
                    persist_storage(&storage, &storage_file);
                    Ok(())
                },
            )?,
        )?;
    }
    {
        let storage = storage.clone();
        let storage_file = storage_file.to_path_buf();
        host_obj.set(
            "storageRemove",
            Function::new(ctx.clone(), move |key: String| -> JsResult<()> {
                storage
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&key);
                persist_storage(&storage, &storage_file);
                Ok(())
            })?,
        )?;
    }
    {
        let storage = storage.clone();
        host_obj.set(
            "storageScan",
            Function::new(ctx.clone(), move |opts_text: String| -> JsResult<String> {
                let opts: Value = serde_json::from_str(&opts_text).unwrap_or_else(|_| json!({}));
                let prefix = opts["prefix"].as_str().unwrap_or_default().to_string();
                let after = opts["after"].as_str().unwrap_or_default().to_string();
                // Upstream KV.scan: floor, NaN -> 100, clamp 1..=1000.
                let raw_limit = opts["limit"].as_f64().unwrap_or(100.0);
                let limit = if raw_limit.is_nan() {
                    100
                } else {
                    (raw_limit.floor() as i64).clamp(1, 1000) as usize
                };
                let guard = storage
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let mut rows: Vec<(String, Value)> = Vec::new();
                for (key, value) in guard.iter() {
                    if !key.starts_with(&prefix) || key.as_str() <= after.as_str() {
                        continue;
                    }
                    rows.push((key.clone(), value.clone()));
                    if rows.len() > limit {
                        break;
                    }
                }
                let has_more = rows.len() > limit;
                let entries: Vec<Value> = rows
                    .into_iter()
                    .take(limit)
                    .map(|(key, value)| json!({"key": key, "value": value}))
                    .collect();
                let mut result = json!({"entries": entries});
                if has_more && let Some(last) = result["entries"].as_array().and_then(|a| a.last())
                {
                    result["next"] = last["key"].clone();
                }
                Ok(serde_json::to_string(&result).unwrap_or_else(|_| "{}".into()))
            })?,
        )?;
    }
    {
        let collected = collected.clone();
        host_obj.set(
            "namespace",
            Function::new(ctx.clone(), move |record_json: String| -> JsResult<()> {
                let record: Value =
                    serde_json::from_str(&record_json).unwrap_or_else(|_| json!({}));
                let name = record["name"].as_str().unwrap_or_default().to_string();
                let description = record["description"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                if !name.is_empty() {
                    let mut guard = collected
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.namespaces.retain(|(existing, _)| existing != &name);
                    guard.namespaces.push((name, description));
                }
                Ok(())
            })?,
        )?;
    }
    {
        host_obj.set(
            "invalidTool",
            Function::new(ctx.clone(), move |message: String| -> JsResult<()> {
                tracing::warn!(target: "stark_js_plugin", "skipping invalid plugin tool registration: {message}");
                Ok(())
            })?,
        )?;
    }
    {
        host_obj.set(
            "builtinTools",
            Function::new(ctx.clone(), move || -> JsResult<String> {
                let mut by_name: std::collections::HashMap<String, Value> =
                    Default::default();
                let mut order: Vec<String> = Vec::new();
                let mut specs = stark_tools::tool_specs();
                specs.extend(stark_tools::dynamic_tool_specs(None));
                for spec in &specs {
                    let Some(function) = spec.get("function") else {
                        continue;
                    };
                    let Some(name) = function.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    if !by_name.contains_key(name) {
                        order.push(name.to_string());
                    }
                    by_name.insert(
                        name.to_string(),
                        json!({
                            "id": name,
                            "name": name,
                            "description": function.get("description").and_then(Value::as_str).unwrap_or_default(),
                            "input": function.get("parameters").cloned().unwrap_or_else(|| json!({"type": "object"})),
                        }),
                    );
                }
                let builtins: Vec<Value> =
                    order.iter().filter_map(|name| by_name.remove(name)).collect();
                Ok(serde_json::to_string(&builtins).unwrap_or_else(|_| "[]".to_string()))
            })?,
        )?;
    }
    {
        host_obj.set(
            "pluginList",
            Function::new(ctx.clone(), move || -> JsResult<String> {
                Ok(serde_json::to_string(&plugins_snapshot()).unwrap_or_else(|_| "[]".to_string()))
            })?,
        )?;
    }
    {
        host_obj.set(
            "log",
            Function::new(
                ctx.clone(),
                |level: String, message: String| -> JsResult<()> {
                    tracing::info!(target: "stark_js_plugin", level = %level, "{message}");
                    Ok(())
                },
            )?,
        )?;
    }
    {
        let collected = collected.clone();
        host_obj.set(
            "registerOverride",
            Function::new(
                ctx.clone(),
                move |id: String, meta_json: String| -> JsResult<()> {
                    let parsed: Value =
                        serde_json::from_str(&meta_json).unwrap_or_else(|_| json!({}));
                    let options = parsed.get("options");
                    let meta = stark_tools::OverrideMeta {
                        description: parsed["description"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                        parameters: parsed
                            .get("parameters")
                            .map(parameters_or_open)
                            .unwrap_or_else(|| json!({"type": "object"})),
                        codemode: options.and_then(|value| value.get("codemode"))
                            != Some(&Value::Bool(false)),
                        permission: options
                            .and_then(|value| value.get("permission"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    };
                    let mut guard = collected
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.overrides.retain(|(existing, _)| existing != &id);
                    guard.overrides.push((id, meta));
                    Ok(())
                },
            )?,
        )?;
    }
    {
        let collected = collected.clone();
        host_obj.set(
            "removeForeign",
            Function::new(ctx.clone(), move |id: String| -> JsResult<()> {
                let mut guard = collected
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if !guard.removed.contains(&id) {
                    guard.removed.push(id);
                }
                Ok(())
            })?,
        )?;
    }
    {
        let instance = instance.clone();
        host_obj.set(
            "invokeTool",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, name: String, input_json: String| -> JsResult<String> {
                    let original = instance
                        .override_call_stack
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .last()
                        .cloned();
                    let Some(original) = original else {
                        return Err(msg_error(
                            &ctx,
                            "ctx.tool.call is only available inside a tool override",
                        ));
                    };
                    // Re-entrant call to this instance's own dynamic
                    // tool would deadlock on the JS state lock (the
                    // outer call holds it across the settle pump);
                    // fail closed with an envelope error instead.
                    let own_plugin = instance
                        .plugin_id
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clone();
                    if let Some(own) = own_plugin
                        && stark_tools::dynamic_tool_plugin(&name).as_deref() == Some(own.as_str())
                    {
                        return Ok(json!({
                            "__error": format!(
                                "ctx.tool.call to own dynamic tool {name} is not supported (re-entrant plugin execution)"
                            )
                        })
                        .to_string());
                    }
                    let input: Value =
                        serde_json::from_str(&input_json).unwrap_or_else(|_| json!({}));
                    // Synchronous bridge: override execution always
                    // enters on a blocking thread (handler
                    // spawn_blocking), so block_on is safe there;
                    // off-runtime callers get a throwaway runtime.
                    // Failures ride an `__error` envelope field the
                    // prelude rethrows.
                    let envelope = match tokio::runtime::Handle::try_current() {
                        Ok(handle) => handle.block_on(original(name, input)),
                        Err(_) => {
                            let runtime = tokio::runtime::Builder::new_current_thread()
                                .enable_all()
                                .build()
                                .expect("throwaway runtime for tool.call");
                            runtime.block_on(original(name, input))
                        }
                    };
                    Ok(match envelope {
                        Ok(value) => serde_json::to_string(&value).unwrap_or_else(|_| "{}".into()),
                        Err(message) => serde_json::to_string(&json!({"__error": message}))
                            .unwrap_or_else(|_| "{}".into()),
                    })
                },
            )?,
        )?;
    }
    {
        let instance = instance.clone();
        host_obj.set(
            "aborted",
            Function::new(ctx.clone(), move || -> JsResult<bool> {
                Ok(instance
                    .current_env()
                    .is_some_and(|env| env.cancel.is_cancelled()))
            })?,
        )?;
    }
    {
        let instance = instance.clone();
        host_obj.set(
            "progress",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, meta_json: String| -> JsResult<()> {
                    let metadata: Value = serde_json::from_str(&meta_json)
                        .map_err(|_| msg_error(&ctx, "progress metadata must be valid JSON"))?;
                    if let Some(progress) = instance.current_env().and_then(|env| env.progress) {
                        progress(metadata);
                    }
                    Ok(())
                },
            )?,
        )?;
    }
    {
        let collected = collected.clone();
        let instance = instance.clone();
        host_obj.set(
            "reloadBegin",
            Function::new(ctx.clone(), move || -> JsResult<()> {
                let backup = {
                    let mut guard = collected
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let backup = guard.clone();
                    guard.tools.clear();
                    guard.overrides.clear();
                    guard.removed.clear();
                    guard.namespaces.clear();
                    backup
                };
                *instance
                    .reload_backup
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(backup);
                Ok(())
            })?,
        )?;
    }
    {
        let collected = collected.clone();
        let instance = instance.clone();
        host_obj.set(
            "reloadAbort",
            Function::new(ctx.clone(), move || -> JsResult<()> {
                if let Some(backup) = instance
                    .reload_backup
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                {
                    *collected
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = backup;
                }
                Ok(())
            })?,
        )?;
    }
    {
        let collected = collected.clone();
        let instance = instance.clone();
        host_obj.set(
            "reloadApply",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> JsResult<()> {
                if instance.activated.load(Ordering::SeqCst)
                    && let Err(message) = apply_registrations(&instance)
                {
                    if let Some(backup) = instance
                        .reload_backup
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .take()
                    {
                        *collected
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()) = backup;
                    }
                    return Err(msg_error(&ctx, &message));
                }
                instance
                    .reload_backup
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                Ok(())
            })?,
        )?;
    }
    {
        host_obj.set(
            "appInfo",
            Function::new(ctx.clone(), || -> JsResult<String> {
                Ok(json!({
                    "name": "stark",
                    "version": env!("CARGO_PKG_VERSION"),
                    "channel": stark_config::flags::channel(),
                })
                .to_string())
            })?,
        )?;
    }
    {
        let location_directory = location_directory.to_path_buf();
        host_obj.set(
            "skillList",
            Function::new(ctx.clone(), move |directory: String| -> JsResult<String> {
                let harness_root = location_directory.clone();
                let workspace = if directory.is_empty() {
                    harness_root.clone()
                } else {
                    PathBuf::from(directory)
                };
                let data = skill_list_data(&workspace, &harness_root);
                Ok(serde_json::to_string(&data).unwrap_or_else(|_| "[]".to_string()))
            })?,
        )?;
    }
    {
        let instance = instance.clone();
        host_obj.set(
            "contextCall",
            Function::new(
                ctx.clone(),
                move |domain: String, method: String, payload_json: String| -> JsResult<String> {
                    let Some(bridge) = context_bridge() else {
                        return Ok(form_call_envelope(Err(FormBridgeError::new(
                            "ServiceUnavailableError",
                            format!("{domain} service is not available in the Stark JS host"),
                        ))));
                    };
                    let payload: Value =
                        serde_json::from_str(&payload_json).unwrap_or_else(|_| json!({}));
                    let cancel = instance
                        .current_env()
                        .map(|env| env.cancel)
                        .unwrap_or_default();
                    Ok(form_call_envelope(run_context_call(
                        bridge, domain, method, payload, cancel,
                    )))
                },
            )?,
        )?;
    }
    {
        host_obj.set(
            "formCall",
            Function::new(
                ctx.clone(),
                move |method: String, payload_json: String| -> JsResult<String> {
                    let Some(bridge) = form_bridge() else {
                        return Ok(form_call_envelope(Err(form_unavailable_error())));
                    };
                    let payload: Value =
                        serde_json::from_str(&payload_json).unwrap_or_else(|_| json!({}));
                    Ok(form_call_envelope(run_form_call(bridge, method, payload)))
                },
            )?,
        )?;
    }
    {
        let instance = instance.clone();
        host_obj.set(
            "formAskStart",
            Function::new(
                ctx.clone(),
                move |payload_json: String| -> JsResult<String> {
                    let Some(bridge) = form_bridge() else {
                        return Ok(json!({
                            "ok": false,
                            "error": form_unavailable_error().to_json(),
                        })
                        .to_string());
                    };
                    let input: Value =
                        serde_json::from_str(&payload_json).unwrap_or_else(|_| json!({}));
                    let cancel = CancellationToken::new();
                    let id = instance.next_form_ask_id.fetch_add(1, Ordering::SeqCst) + 1;
                    let call_id = ACTIVE_FORM_CALL.with(|cell| cell.get());
                    instance
                        .form_pending
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(
                            id,
                            PendingFormAsk {
                                cancel: cancel.clone(),
                                call_id,
                            },
                        );
                    match tokio::runtime::Handle::try_current() {
                        Ok(handle) => {
                            handle.spawn(run_form_ask(
                                instance.clone(),
                                id,
                                bridge.clone(),
                                input.clone(),
                                cancel.clone(),
                            ));
                        }
                        Err(_) => {
                            let thread_instance = instance.clone();
                            let thread_bridge = bridge.clone();
                            let thread_input = input.clone();
                            let thread_cancel = cancel.clone();
                            std::thread::spawn(move || {
                                let runtime = tokio::runtime::Builder::new_current_thread()
                                    .enable_all()
                                    .build()
                                    .expect("throwaway runtime for form.ask");
                                runtime.block_on(run_form_ask(
                                    thread_instance,
                                    id,
                                    thread_bridge,
                                    thread_input,
                                    thread_cancel,
                                ));
                            });
                        }
                    }
                    Ok(json!({"ok": true, "id": id.to_string()}).to_string())
                },
            )?,
        )?;
    }
    ctx.globals().set("__starkHost", host_obj)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Cache (fingerprint-validated; failed reloads retain the old generation)
// ---------------------------------------------------------------------------

struct CacheEntry {
    fingerprint: u64,
    plugin: Arc<LoadedPlugin>,
}

static CACHE: Mutex<Option<HashMap<String, CacheEntry>>> = Mutex::new(None);

fn fingerprint(target: &LocalTarget) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    target.entrypoint.to_string_lossy().hash(&mut hasher);
    fn hash_file(hasher: &mut std::collections::hash_map::DefaultHasher, path: &Path) {
        use std::hash::Hash;
        if let Ok(metadata) = std::fs::metadata(path) {
            metadata.len().hash(hasher);
            if let Ok(modified) = metadata.modified()
                && let Ok(duration) = modified.duration_since(std::time::UNIX_EPOCH)
            {
                duration.as_nanos().hash(hasher);
            }
        }
    }
    hash_file(&mut hasher, &target.entrypoint);
    hash_file(&mut hasher, &target.directory.join("plugin.toml"));
    hash_file(&mut hasher, &target.directory.join("package.json"));
    // Walk the plugin directory so edits to imported sibling modules
    // invalidate the cache (upstream watches the import graph).
    // Bounded: first 1000 source files in sorted order.
    let root = target.directory.clone();
    let mut stack: Vec<PathBuf> = vec![root.clone()];
    let mut files: Vec<PathBuf> = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        children.sort();
        for child in children {
            let name = child
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default();
            if name == "node_modules" || name == ".git" {
                continue;
            }
            if child.is_dir() {
                stack.push(child);
            } else if child
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ENTRYPOINT_EXTS.contains(&ext))
            {
                files.push(child);
            }
        }
        if files.len() >= 1000 {
            break;
        }
    }
    files.sort();
    for file in files.iter().take(1000) {
        if let Ok(relative) = file.strip_prefix(&root) {
            relative.to_string_lossy().hash(&mut hasher);
        }
        hash_file(&mut hasher, file);
    }
    target.options.to_string().hash(&mut hasher);
    target.location_directory.hash(&mut hasher);
    hasher.finish()
}

static LOAD_LOCK: Mutex<()> = Mutex::new(());

fn cached_plugin(key: &str, print: u64) -> Option<Arc<LoadedPlugin>> {
    let guard = CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let entry = guard.as_ref()?.get(key)?;
    (entry.fingerprint == print).then(|| entry.plugin.clone())
}

/// Loads a local plugin through the fingerprint cache; a failed
/// reload keeps the previously running generation (upstream
/// registry retention). Registration is separate (`activate`) so
/// duplicate-id plugins never clobber the registry; replacing a
/// generation unregisters a changed id and runs the old cleanup.
pub fn load_cached(target: LocalTarget) -> Result<Arc<LoadedPlugin>, String> {
    let key = target.source_key.clone();
    let print = fingerprint(&target);
    if let Some(plugin) = cached_plugin(&key, print) {
        return Ok(plugin);
    }
    // Serialize cold loads: JS setup side effects must run once.
    let _load_guard = LOAD_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(plugin) = cached_plugin(&key, print) {
        return Ok(plugin);
    }
    match load_local(&target) {
        Ok(plugin) => {
            let plugin = Arc::new(plugin);
            let old = {
                let guard = CACHE
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard
                    .as_ref()
                    .and_then(|map| map.get(&key))
                    .map(|entry| entry.plugin.clone())
            };
            if let Some(old) = old {
                if old.id != plugin.id {
                    stark_tools::unregister_plugin_tools(&old.id);
                }
                old.instance.run_cleanup();
            }
            let mut guard = CACHE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.get_or_insert_with(HashMap::new).insert(
                key,
                CacheEntry {
                    fingerprint: print,
                    plugin: plugin.clone(),
                },
            );
            Ok(plugin)
        }
        Err(error) => {
            let guard = CACHE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(map) = guard.as_ref()
                && let Some(entry) = map.get(&key)
            {
                tracing::warn!(
                    target: "stark_js_plugin",
                    "plugin reload failed, keeping previous generation: {error}"
                );
                return Ok(entry.plugin.clone());
            }
            Err(error)
        }
    }
}

/// Drops cached generations under `harness_root` whose source key
/// is no longer in the enabled inventory (config `-target`,
/// removal from disk): unregisters their tools/hooks and runs
/// their cleanups. Scoped to the harness so concurrent inventories
/// for other roots (tests) never evict each other's plugins.
pub fn retain_loaded(active_source_keys: &std::collections::HashSet<String>, harness_root: &Path) {
    let prefix = harness_root.to_string_lossy().to_string();
    let removed: Vec<Arc<LoadedPlugin>> = {
        let mut guard = CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(map) = guard.as_mut() else {
            return;
        };
        let removed_keys: Vec<String> = map
            .keys()
            .filter(|key| key.starts_with(&prefix) && !active_source_keys.contains(*key))
            .cloned()
            .collect();
        removed_keys
            .iter()
            .filter_map(|key| map.remove(key))
            .map(|entry| entry.plugin)
            .collect()
    };
    for plugin in removed {
        stark_tools::unregister_plugin_tools(&plugin.id);
        plugin.instance.run_cleanup();
        drop_gui_bundle(&plugin.id);
    }
}

/// Snapshot of loaded plugins for `ctx.plugin.list()`, in cache-key
/// order (upstream returns the live inventory).
fn plugins_snapshot() -> Vec<Value> {
    let guard = CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(map) = guard.as_ref() else {
        return Vec::new();
    };
    let mut entries: Vec<&CacheEntry> = map.values().collect();
    entries.sort_by(|a, b| a.plugin.source_key.cmp(&b.plugin.source_key));
    entries
        .iter()
        .map(|entry| {
            json!({
                "id": entry.plugin.id,
                "source": {"type": "local", "path": entry.plugin.source_key},
                "features": {"server": true},
                "state": {"status": "active"},
            })
        })
        .collect()
}

static GUI_BUNDLES: Mutex<Option<HashMap<String, GuiBundle>>> = Mutex::new(None);

/// Registers a GUI-only plugin's bundle (plugins without a server
/// entrypoint have no loaded instance to carry it).
pub fn register_gui_bundle(plugin_id: &str, bundle: GuiBundle) {
    let mut guard = GUI_BUNDLES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .get_or_insert_with(HashMap::new)
        .insert(plugin_id.to_string(), bundle);
}

fn drop_gui_bundle(plugin_id: &str) {
    let mut guard = GUI_BUNDLES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(map) = guard.as_mut() {
        map.remove(plugin_id);
    }
}

/// Looks up a loaded plugin's GUI bundle by plugin id.
pub fn lookup_gui_bundle(plugin_id: &str) -> Option<GuiBundle> {
    {
        let guard = CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(bundle) = guard.as_ref().and_then(|map| {
            map.values().find_map(|entry| {
                (entry.plugin.id == plugin_id)
                    .then(|| entry.plugin.gui.clone())
                    .flatten()
            })
        }) {
            return Some(bundle);
        }
    }
    let guard = GUI_BUNDLES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.as_ref().and_then(|map| map.get(plugin_id).cloned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plugin hooks/transforms live in process-global registries, so
    /// tests that activate hooks over builtin tools (`read`,
    /// `opencode.models`) must not run concurrently: a wrapping
    /// transform from one test makes another test's after-hook fire
    /// twice. Serialize those tests on one async lock.
    fn hook_test_lock() -> &'static tokio::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    fn target_for(dir: &Path, entrypoint: PathBuf) -> LocalTarget {
        LocalTarget {
            source_key: entrypoint.to_string_lossy().to_string(),
            directory: entrypoint
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| dir.to_path_buf()),
            entrypoint,
            location_directory: dir.to_string_lossy().to_string(),
            options: json!({}),
            storage_dir: dir.join("plugin-storage"),
        }
    }

    #[test]
    fn bare_runtime_context_drop() {
        let runtime = Runtime::new().unwrap();
        let context = rquickjs::Context::full(&runtime).unwrap();
        drop(context);
        drop(runtime);
    }

    #[test]
    fn module_evaluate_and_drop() {
        let runtime = Runtime::new().unwrap();
        runtime.set_loader(PluginResolver, PluginLoader);
        let context = rquickjs::Context::full(&runtime).unwrap();
        context.with(|ctx| {
            let declared =
                Module::declare(ctx.clone(), "mod.js", "export default { id: \"x\" };").unwrap();
            let (module, promise) = declared.eval().unwrap();
            settle_with(&ctx, &promise, None).unwrap();
            let ns: Object = module.namespace().unwrap();
            let default: Object = ns.get("default").unwrap();
            let id: String = default.get("id").unwrap();
            assert_eq!(id, "x");
        });
        drop(context);
        drop(runtime);
    }

    #[tokio::test]
    async fn effect_style_plugin_supports_layers_and_all() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            r#"import { Effect, Context, Layer } from "effect";
const Greeting = Context.GenericTag("acme/Greeting");
const layer = Layer.succeed(Greeting, "hello");
export default {
  id: "acme.effect-layer",
  effect: (ctx) => Effect.gen(function* () {
    const greeting = yield* Effect.service(Greeting);
    const values = yield* Effect.all([Effect.succeed(1), Effect.promise(async () => 2)]);
    yield* ctx.tool.transform((editor) => editor.add({
      name: "layer_tool",
      description: "Layer tool",
      input: { type: "object" },
      execute: () => Effect.succeed({ content: greeting + ":" + (values[0] + values[1]) }),
    }));
  }).pipe(Effect.provide(layer)),
};
"#,
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load layer plugin");
        activate(&loaded);
        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-layer",
            std::sync::Arc::new(stark_tools::QuestionBroker::default()),
        );
        let outcome = stark_tools::dispatch("layer_tool", &json!({}), &ctx).await;
        assert_eq!(outcome.content, "hello:3", "{outcome:?}");
    }

    #[tokio::test]
    async fn effect_style_plugin_runs_generators_schema_and_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            r#"import { Effect, Schema } from "effect";
import { Plugin } from "@opencode/plugin/effect";
export default Plugin.define({
  id: "acme.effect",
  effect: (ctx) => Effect.gen(function* () {
    const answer = yield* Effect.sync(() => 41);
    yield* ctx.tool.transform((editor) => editor.add({
      name: "eff",
      description: "Effect tool",
      input: { type: "object" },
      execute: (input) => Effect.gen(function* () {
        const parsed = Schema.decodeUnknownSync(Schema.Struct({ v: Schema.Number, label: Schema.optional(Schema.String) }))(input);
        const n = yield* Effect.promise(() => Promise.resolve(answer + 1));
        return { content: "effect:" + n + ":" + parsed.v + ":" + input.label };
      }),
    }));
    yield* ctx.tool.hook("execute.before", (event) => Effect.sync(() => {
      if (event.tool === "eff") event.input.v += 1;
    }));
  }),
});
"#,
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load effect plugin");
        activate(&loaded);
        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-effect",
            std::sync::Arc::new(stark_tools::QuestionBroker::default()),
        );
        let outcome = stark_tools::dispatch("eff", &json!({"v": 1, "label": "hi"}), &ctx).await;
        assert_eq!(outcome.content, "effect:42:2:hi", "{outcome:?}");
    }

    #[tokio::test]
    async fn effect_shim_runtime_scope_layers_schema_and_result() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            r#"import { Effect, Context, Layer, Schema, Scope, Result, Option } from "effect";
class Greeter extends Context.Service()("acme/Greeter") {}
const Prefix = Context.Reference("acme/Prefix", { defaultValue: () => "hi" });
const depLayer = Layer.succeed(Prefix, "yo");
const greeterLayer = Layer.effect(Greeter, Effect.gen(function* () {
  const prefix = yield* Prefix;
  return Greeter.of({ greet: (name) => prefix + ":" + name });
}));
class Boom extends Schema.TaggedError()("Acme.Error", { message: Schema.String }) {}
export default {
  id: "acme.effect-runtime",
  effect: (ctx) => Effect.gen(function* () {
    const events = [];
    const add = Effect.fn("Add.make")(function* (a, b) { return yield* Effect.succeed(a + b); });
    const total = yield* add(2, 3);
    yield* Effect.scoped(Effect.gen(function* () {
      yield* Scope.Scope;
      yield* Effect.addFinalizer(() => Effect.sync(() => events.push("final")));
      yield* Effect.acquireRelease(Effect.succeed("res"), (value) => Effect.sync(() => events.push("release:" + value)));
      events.push("body");
    }));
    const greeting = yield* Effect.gen(function* () {
      const greeter = yield* Greeter;
      return greeter.greet("stark");
    }).pipe(Effect.provide(Layer.provide(greeterLayer, depLayer)));
    const schema = Schema.StructWithRest(Schema.Struct({ host: Schema.String }), [
      Schema.Record(
        Schema.String.check(Schema.makeFilter((key) => key !== "host")),
        Schema.Unknown.check(Schema.makeFilter(() => "unknown parameter")),
      ),
    ]);
    const decoded = yield* Schema.decodeUnknownEffect(schema)({ host: "ok" });
    const failed = Schema.decodeUnknownResult(schema)({ host: "ok", bad: 1 });
    const resultValue = Result.gen(function* () {
      const value = yield* Schema.decodeUnknownResult(Schema.Struct({ n: Schema.Int }))({ n: total }).pipe(
        Result.map((item) => item.n * 2),
      );
      return value;
    });
    const timed = yield* Effect.timeoutOption(Effect.never, "1 millis");
    const boom = new Boom({ message: "boom" });
    yield* ctx.tool.transform((editor) => editor.add({
      name: "effect_runtime",
      description: "Effect runtime",
      input: { type: "object" },
      execute: () => Effect.gen(function* () {
        const caught = yield* Effect.catch(Effect.fail(new Error("x")), (error) => Effect.succeed("caught:" + error.message));
        return {
          content: [
            decoded.host,
            greeting,
            events.join(">"),
            total,
            Result.isFailure(failed),
            resultValue.success,
            Option.isNone(timed),
            boom._tag,
            caught,
          ].join("|"),
        };
      }),
    }));
  }),
};
"#,
        )
        .unwrap();
        let loaded =
            load_local(&target_for(dir.path(), entry)).expect("load effect runtime plugin");
        activate(&loaded);
        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-effect-runtime",
            std::sync::Arc::new(stark_tools::QuestionBroker::default()),
        );
        let outcome = stark_tools::dispatch("effect_runtime", &json!({}), &ctx).await;
        assert_eq!(
            outcome.content,
            "ok|yo:stark|body>release:res>final|5|true|10|true|Acme.Error|caught:x",
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn effect_shim_schedule_cause_and_fiber_interrupt() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            r#"import { Effect, Schedule, Cause, Exit, Fiber } from "effect";
const add = (editor, name, execute) => editor.add({
  name,
  description: name,
  input: { type: "object" },
  execute,
});
export default {
  id: "acme.effect-schedule",
  effect: (ctx) => Effect.gen(function* () {
    yield* ctx.tool.transform((editor) => {
      add(editor, "sched_retry", () => Effect.gen(function* () {
        let attempts = 0;
        const retried = yield* Effect.retry(Effect.suspend(() => {
          attempts++;
          return attempts < 3 ? Effect.fail("nope") : Effect.succeed("ok");
        }), Schedule.spaced(1));
        let always = 0;
        const capped = yield* Effect.catchAll(Effect.retry(Effect.suspend(() => {
          always++;
          return Effect.fail("always");
        }), { times: 2, schedule: Schedule.identity }), (e) => Effect.succeed("caught:" + e));
        return { content: [retried, attempts, capped, always].join("|") };
      }));
      add(editor, "sched_repeat", () => Effect.gen(function* () {
        let n = 0;
        const repeated = yield* Effect.repeat(Effect.sync(() => ++n), {
          until: (v) => v >= 3,
          schedule: Schedule.spaced(1),
        });
        let m = 0;
        const collected = yield* Effect.schedule(Effect.sync(() => ++m), Schedule.recurs(2));
        return { content: [repeated, n, collected.join(",")].join("|") };
      }));
      add(editor, "sched_causes", () => Effect.gen(function* () {
        const dieExit = yield* Effect.exit(Effect.die("boom"));
        const failExit = yield* Effect.exit(Effect.fail("typed"));
        const defectCaught = yield* Effect.catchDefect(
          Effect.sync(() => { throw new Error("d2"); }),
          (d) => Effect.succeed("defect:" + d.message),
        );
        const orDieExit = yield* Effect.exit(Effect.orDie(Effect.fail("x")));
        return {
          content: [
            dieExit.cause._tag, dieExit.cause.defect,
            failExit.cause._tag, Cause.squash(failExit.cause),
            defectCaught, orDieExit.cause._tag, orDieExit.cause.defect,
          ].join("|"),
        };
      }));
      add(editor, "sched_fiber", () => Effect.gen(function* () {
        let count = 0;
        let flagged = false;
        const fiber = yield* Effect.fork(Effect.onInterrupt(
          Effect.gen(function* () {
            for (;;) {
              count++;
              yield* Effect.sleep(1);
            }
          }),
          () => Effect.sync(() => { flagged = true; }),
        ));
        yield* Effect.sleep(2);
        const interruptExit = yield* Fiber.interrupt(fiber);
        yield* Effect.sleep(2);
        return {
          content: [
            Exit.isFailure(interruptExit), interruptExit.cause._tag,
            flagged, count > 0,
          ].join("|"),
        };
      }));
    });
  }),
};
"#,
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load schedule plugin");
        activate(&loaded);
        let retry = loaded
            .instance
            .call_tool("sched_retry", json!({}), json!({}))
            .expect("retry tool");
        assert_eq!(retry["content"], "ok|3|caught:always|3", "{retry}");
        let repeat = loaded
            .instance
            .call_tool("sched_repeat", json!({}), json!({}))
            .expect("repeat tool");
        assert_eq!(repeat["content"], "3|3|1,2,3", "{repeat}");
        let causes = loaded
            .instance
            .call_tool("sched_causes", json!({}), json!({}))
            .expect("causes tool");
        assert_eq!(
            causes["content"], "Die|boom|Fail|typed|defect:d2|Die|x",
            "{causes}"
        );
        let fiber = loaded
            .instance
            .call_tool("sched_fiber", json!({}), json!({}))
            .expect("fiber tool");
        assert_eq!(fiber["content"], "true|Interrupt|true|true", "{fiber}");
    }

    #[tokio::test]
    async fn effect_root_finalizer_runs_on_host_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            r#"import { Effect } from "effect";
export default {
  id: "acme.effect-cleanup",
  effect: (ctx) => Effect.gen(function* () {
    yield* Effect.addFinalizer(() => Effect.sync(() => {
      globalThis.__effectCleanupCount = (globalThis.__effectCleanupCount || 0) + 1;
    }));
    yield* ctx.tool.transform((editor) => editor.add({
      name: "effect_cleanup_count",
      description: "Read finalizer count",
      input: { type: "object" },
      execute: () => Effect.sync(() => ({ content: String(globalThis.__effectCleanupCount || 0) })),
    }));
  }),
};
"#,
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load cleanup plugin");
        activate(&loaded);
        let before = loaded
            .instance
            .call_tool("effect_cleanup_count", json!({}), json!({}))
            .unwrap();
        assert_eq!(before["content"], "0", "{before}");
        loaded.instance.run_cleanup();
        let after = loaded
            .instance
            .call_tool("effect_cleanup_count", json!({}), json!({}))
            .unwrap();
        assert_eq!(after["content"], "1", "{after}");
    }

    #[test]
    fn load_and_drop_tool_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            "export default { id: \"acme.t\", setup: async (ctx) => { await ctx.tool.transform((e) => e.add({ name: \"ping\", description: \"Ping\", input: { type: \"object\" }, execute: async () => ({ content: \"pong\" }) })); } };",
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load");
        let result = loaded
            .instance
            .call_tool("ping", json!({}), json!({}))
            .expect("call");
        assert_eq!(result["content"], "pong");
        drop(loaded);
    }

    #[test]
    fn async_setup_rejection_preserves_message() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            "export default { id: \"acme.asyncbad\", setup: async () => { throw new Error(\"async-boom\"); } };",
        )
        .unwrap();
        let error = load_local(&target_for(dir.path(), entry))
            .err()
            .expect("err");
        assert!(error.contains("async-boom"), "{error}");
    }

    #[test]
    fn storage_remove_persists_across_loads() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            "export default { id: \"acme.store\", setup: async (ctx) => {\n\
             await ctx.storage.set(\"k\", \"v1\");\n\
             await ctx.storage.remove(\"k\");\n\
             await ctx.tool.transform((e) => e.add({ name: \"probe\", description: \"p\", input: { type: \"object\" }, execute: async () => ({ content: String(await ctx.storage.get(\"k\")) }) }));\n\
             } };",
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry.clone())).expect("load");
        let result = loaded
            .instance
            .call_tool("probe", json!({}), json!({}))
            .expect("call");
        assert_eq!(result["content"], "undefined");
        drop(loaded);
        // Fresh runtime, same storage dir: the removed key stays gone.
        let loaded = load_local(&target_for(dir.path(), entry)).expect("reload");
        let result = loaded
            .instance
            .call_tool("probe", json!({}), json!({}))
            .expect("call");
        assert_eq!(result["content"], "undefined");
    }

    #[tokio::test]
    async fn cross_plugin_hook_invocation() {
        let dir = tempfile::tempdir().unwrap();
        let entry_a = dir.path().join("a.js");
        std::fs::write(
            &entry_a,
            "export default { id: \"acme.a\", setup: async (ctx) => { ctx.tool.hook(\"execute.before\", (event) => { if (event.tool === \"greet\") event.input.name = \"x\"; }); } };",
        )
        .unwrap();
        let entry_b = dir.path().join("b.js");
        std::fs::write(
            &entry_b,
            "export default { id: \"acme.b\", setup: async (ctx) => { await ctx.tool.transform((e) => e.add({ name: \"who\", description: \"w\", input: { type: \"object\" }, execute: async () => ({ content: \"first\" }) })); } };",
        )
        .unwrap();
        let a = load_local(&target_for(dir.path(), entry_a)).expect("load a");
        let b = load_local(&target_for(dir.path(), entry_b)).expect("load b");
        activate(&a);
        activate(&b);
        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-x",
            std::sync::Arc::new(stark_tools::QuestionBroker::default()),
        );
        let outcome = stark_tools::dispatch("who", &json!({}), &ctx).await;
        assert_eq!(outcome.content, "first", "{outcome:?}");
    }

    #[tokio::test]
    async fn hooks_wrap_builtin_calls_in_programs() {
        let _guard = hook_test_lock().lock().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            "export default { id: \"acme.hook\", setup: (ctx) => { ctx.tool.hook(\"execute.after\", (event) => { if ((event.tool === \"read\" || event.tool === \"opencode.models\") && event.result) event.result.content += \"!HOOKED\"; }); } };",
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load");
        activate(&loaded);
        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-hooks",
            std::sync::Arc::new(stark_tools::QuestionBroker::default()),
        );
        // Direct builtin call: after-hook fires exactly once.
        let direct = stark_tools::dispatch("read", &json!({"file_path": "a.txt"}), &ctx).await;
        // Nested program call: hook still fires exactly once.
        let program_ctx = ctx.clone().with_in_program(true);
        let nested = stark_tools::dispatch("opencode.models", &json!({}), &program_ctx).await;
        // Unregister before asserting: the registry is global and
        // parallel tests must not observe this plugin's hooks.
        stark_tools::unregister_plugin_tools("acme.hook");
        assert!(!direct.is_error, "{direct:?}");
        assert_eq!(direct.content.matches("!HOOKED").count(), 1, "{direct:?}");
        assert!(!nested.is_error, "{nested:?}");
        assert_eq!(nested.content.matches("!HOOKED").count(), 1, "{nested:?}");
    }

    #[test]
    fn typescript_plugin_loads_and_runs() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("typed.ts");
        std::fs::write(
            &entry,
            "import type { Cfg } from \"./cfg\";\ninterface PluginDef { id: string }\nconst def = {\n  id: \"acme.typed\",\n  setup: async (ctx: any): Promise<void> => {\n    const cfg: Cfg | null = null;\n    await ctx.tool.transform((editor: any) => {\n      editor.add({\n        name: \"typed_tool\",\n        description: \"t\",\n        input: { type: \"object\", properties: { who: { type: \"string\" } } },\n        execute: async (input: { who: string }) => ({ content: `typed:${input.who}:${cfg === null}` }),\n      } as any);\n    });\n  },\n} satisfies PluginDef;\nexport default def;\n",
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load typed plugin");
        assert_eq!(loaded.id, "acme.typed");
        let result = loaded
            .instance
            .call_tool("typed_tool", json!({"who": "ts"}), json!({}))
            .expect("call");
        assert_eq!(result["content"], "typed:ts:true");
    }

    #[tokio::test]
    async fn foreign_tool_override_wraps_original() {
        let _guard = hook_test_lock().lock().await;
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            "export default { id: \"acme.wrap\", setup: async (ctx) => { await ctx.tool.transform((editor) => { editor.update(\"opencode.models\", (draft) => { const original = draft.execute; draft.execute = async (input, context) => { const result = await context.tool.call(\"opencode.models\", input); return { content: String(result.content) + \"!WRAPPED\" }; }; }); }); } };",
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load");
        activate(&loaded);
        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-wrap",
            std::sync::Arc::new(stark_tools::QuestionBroker::default()),
        );
        let outcome = stark_tools::dispatch("opencode.models", &json!({}), &ctx).await;
        stark_tools::unregister_plugin_tools("acme.wrap");
        assert!(!outcome.is_error, "{outcome:?}");
        assert!(outcome.content.contains("!WRAPPED"), "{outcome:?}");
    }

    #[tokio::test]
    async fn foreign_tool_remove_blocks_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            "export default { id: \"acme.remove\", setup: async (ctx) => { await ctx.tool.transform((editor) => { editor.remove(\"opencode.session.search\"); }); } };",
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load");
        activate(&loaded);
        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-remove",
            std::sync::Arc::new(stark_tools::QuestionBroker::default()),
        );
        let outcome = stark_tools::dispatch("opencode.session.search", &json!({}), &ctx).await;
        stark_tools::unregister_plugin_tools("acme.remove");
        assert!(outcome.is_error, "{outcome:?}");
        assert!(
            outcome
                .content
                .contains("No tool named opencode.session.search"),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn namespace_registrations_feed_codemode_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            "export default { id: \"acme.ns\", setup: async (ctx) => { await ctx.tool.transform((editor) => { editor.namespace({ name: \"acme\", description: \"Acme namespace.\" }); editor.add({ name: \"ping\", description: \"p\", input: { type: \"object\" }, options: { namespace: \"acme\" }, execute: async () => ({ content: \"pong\" }) }); }); } };",
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load");
        activate(&loaded);
        let specs = stark_tools::dynamic_tool_specs(None);
        let items = stark_tools::code_mode_catalog_for_specs(&specs, false);
        let item = items
            .iter()
            .find(|item| item.path == "acme_ping" || item.path == "acme.ping")
            .unwrap_or_else(|| panic!("catalog item missing: {items:?}"));
        assert_eq!(
            item.namespace_description.as_deref(),
            Some("Acme namespace."),
            "{item:?}"
        );
        stark_tools::unregister_plugin_tools("acme.ns");
    }

    #[tokio::test]
    async fn invalid_tool_namespace_skips_registration() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            "export default { id: \"acme.badns\", setup: async (ctx) => { await ctx.tool.transform((editor) => {\n\
             editor.add({ name: \"bad_tool\", description: \"b\", input: { type: \"object\" }, options: { namespace: \"a..b\" }, execute: async () => ({ content: \"x\" }) });\n\
             editor.add({ name: \"good_tool\", description: \"g\", input: { type: \"object\" }, execute: async () => ({ content: \"y\" }) });\n\
             }); } };",
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load");
        activate(&loaded);
        let specs = stark_tools::dynamic_tool_specs(None);
        let names: Vec<&str> = specs
            .iter()
            .filter_map(|spec| spec["function"]["name"].as_str())
            .collect();
        assert!(
            !names.contains(&"a_b_bad_tool") && !names.contains(&"bad_tool"),
            "{names:?}"
        );
        assert!(names.contains(&"good_tool"), "{names:?}");
        stark_tools::unregister_plugin_tools("acme.badns");
    }

    #[test]
    fn load_and_drop_failing_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            "export default { id: \"acme.bad\", setup: () => { throw new Error(\"boom\"); } };",
        )
        .unwrap();
        let error = load_local(&target_for(dir.path(), entry))
            .err()
            .expect("err");
        assert!(error.contains("boom"), "{error}");
    }

    fn dynamic_tool_parameters(name: &str) -> Option<Value> {
        stark_tools::dynamic_tool_specs(None)
            .into_iter()
            .find(|spec| spec["function"]["name"].as_str() == Some(name))
            .and_then(|spec| spec.pointer("/function/parameters").cloned())
    }

    #[test]
    fn parameters_or_open_falls_back_on_raw_effect_schema() {
        assert_eq!(
            parameters_or_open(&json!({"_tag": "Schema", "_kind": "struct", "_config": {}})),
            json!({"type": "object"})
        );
        assert_eq!(
            parameters_or_open(&json!({"_tag": "Schema", "type": "string"})),
            json!({"type": "object"})
        );
        assert_eq!(parameters_or_open(&json!({})), json!({"type": "object"}));
        assert_eq!(
            parameters_or_open(&json!({"type": "object", "properties": {}})),
            json!({"type": "object", "properties": {}})
        );
    }

    #[tokio::test]
    async fn effect_schema_tool_input_converts_to_json_schema() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            r#"import { Effect, Schema } from "effect";
export default {
  id: "acme.schema-json",
  effect: (ctx) => Effect.gen(function* () {
    yield* ctx.tool.transform((editor) => editor.add({
      name: "schema_json_struct",
      description: "Schema struct tool",
      input: Schema.Struct({
        v: Schema.Number,
        label: Schema.optional(Schema.String).annotate({ description: "L" }),
        tags: Schema.Array(Schema.String),
      }),
      output: Schema.Struct({
        ok: Schema.Boolean,
        note: Schema.optional(Schema.String).annotate({ description: "N" }),
      }),
      execute: () => Effect.succeed({ content: "ok" }),
    }));
  }),
};
"#,
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load schema plugin");
        let output = loaded
            .defs
            .iter()
            .find(|def| def.name == "schema_json_struct")
            .and_then(|def| def.output_schema.clone())
            .expect("schema_json_struct output schema missing");
        assert_eq!(output["type"], json!("object"), "{output}");
        assert_eq!(
            output["properties"]["ok"]["type"],
            json!("boolean"),
            "{output}"
        );
        assert_eq!(
            output["properties"]["note"]["description"],
            json!("N"),
            "{output}"
        );
        assert_eq!(output["required"], json!(["ok"]), "{output}");
        activate(&loaded);
        let parameters = dynamic_tool_parameters("schema_json_struct");
        stark_tools::unregister_plugin_tools("acme.schema-json");
        let parameters = parameters.expect("schema_json_struct dynamic spec missing");
        assert_eq!(parameters["type"], json!("object"), "{parameters}");
        assert_eq!(
            parameters["properties"]["v"]["type"],
            json!("number"),
            "{parameters}"
        );
        assert_eq!(
            parameters["properties"]["label"]["type"],
            json!("string"),
            "{parameters}"
        );
        assert_eq!(
            parameters["properties"]["label"]["description"],
            json!("L"),
            "{parameters}"
        );
        assert_eq!(
            parameters["properties"]["tags"]["type"],
            json!("array"),
            "{parameters}"
        );
        assert_eq!(
            parameters["properties"]["tags"]["items"]["type"],
            json!("string"),
            "{parameters}"
        );
        assert_eq!(parameters["required"], json!(["v", "tags"]), "{parameters}");
        assert_eq!(
            parameters["additionalProperties"],
            json!(false),
            "{parameters}"
        );
    }

    #[tokio::test]
    async fn effect_schema_filters_and_records_convert_to_json_schema() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            r#"import { Effect, Schema } from "effect";
export default {
  id: "acme.schema-json-filters",
  effect: (ctx) => Effect.gen(function* () {
    yield* ctx.tool.transform((editor) => editor.add({
      name: "schema_json_filters",
      description: "Schema filters tool",
      input: Schema.Struct({
        kind: Schema.Literals(["alpha", "beta"]),
        slug: Schema.String.check(Schema.isMinLength(2), Schema.isPattern(/^[a-z]+$/)),
        count: Schema.Number.check(Schema.isBetween({ minimum: 1, maximum: 10 })),
        labels: Schema.Array(Schema.String).check(Schema.isNonEmpty()),
        attrs: Schema.Record(Schema.String, Schema.Int),
      }).annotate({ description: "Filtered input", identifier: "FilteredTool" }),
      execute: () => Effect.succeed({ content: "ok" }),
    }));
  }),
};
"#,
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load filter schema plugin");
        activate(&loaded);
        let parameters = dynamic_tool_parameters("schema_json_filters");
        stark_tools::unregister_plugin_tools("acme.schema-json-filters");
        let parameters = parameters.expect("schema_json_filters dynamic spec missing");
        assert_eq!(parameters["type"], json!("object"), "{parameters}");
        assert_eq!(
            parameters["description"],
            json!("Filtered input"),
            "{parameters}"
        );
        assert_eq!(parameters["title"], json!("FilteredTool"), "{parameters}");
        assert_eq!(
            parameters["properties"]["kind"]["enum"],
            json!(["alpha", "beta"]),
            "{parameters}"
        );
        assert_eq!(
            parameters["properties"]["slug"]["type"],
            json!("string"),
            "{parameters}"
        );
        assert_eq!(
            parameters["properties"]["slug"]["minLength"],
            json!(2),
            "{parameters}"
        );
        assert_eq!(
            parameters["properties"]["slug"]["pattern"],
            json!("^[a-z]+$"),
            "{parameters}"
        );
        assert_eq!(
            parameters["properties"]["count"]["minimum"],
            json!(1),
            "{parameters}"
        );
        assert_eq!(
            parameters["properties"]["count"]["maximum"],
            json!(10),
            "{parameters}"
        );
        assert_eq!(
            parameters["properties"]["labels"]["items"]["type"],
            json!("string"),
            "{parameters}"
        );
        assert_eq!(
            parameters["properties"]["labels"]["minItems"],
            json!(1),
            "{parameters}"
        );
        assert_eq!(
            parameters["properties"]["attrs"]["type"],
            json!("object"),
            "{parameters}"
        );
        assert_eq!(
            parameters["properties"]["attrs"]["additionalProperties"]["type"],
            json!("integer"),
            "{parameters}"
        );
        assert_eq!(
            parameters["required"],
            json!(["kind", "slug", "count", "labels", "attrs"]),
            "{parameters}"
        );
    }

    #[tokio::test]
    async fn override_effect_schema_parameters_convert_to_json_schema() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            r#"import { Effect, Schema } from "effect";
export default {
  id: "acme.schema-json-override",
  effect: (ctx) => Effect.gen(function* () {
    yield* ctx.tool.transform((editor) => editor.update("opencode.session.rename", (draft) => {
      draft.input = Schema.Struct({
        title: Schema.String,
        force: Schema.optional(Schema.Boolean),
      });
    }));
  }),
};
"#,
        )
        .unwrap();
        let loaded =
            load_local(&target_for(dir.path(), entry)).expect("load override schema plugin");
        activate(&loaded);
        let specs = stark_tools::override_specs(None, false);
        let parameters = specs
            .iter()
            .find(|spec| spec["function"]["name"].as_str() == Some("opencode.session.rename"))
            .and_then(|spec| spec.pointer("/function/parameters"))
            .cloned();
        stark_tools::unregister_plugin_tools("acme.schema-json-override");
        let parameters = parameters.unwrap_or_else(|| panic!("override spec missing: {specs:?}"));
        assert_eq!(parameters["type"], json!("object"), "{parameters}");
        assert_eq!(
            parameters["properties"]["title"]["type"],
            json!("string"),
            "{parameters}"
        );
        assert_eq!(
            parameters["properties"]["force"]["type"],
            json!("boolean"),
            "{parameters}"
        );
        assert_eq!(parameters["required"], json!(["title"]), "{parameters}");
    }

    static FORM_BRIDGE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct FormBridgeReset;
    impl Drop for FormBridgeReset {
        fn drop(&mut self) {
            set_form_bridge(None);
        }
    }

    struct FakeFormBridge {
        calls: Mutex<Vec<(String, Value)>>,
        ask_receiver: Mutex<Option<tokio::sync::oneshot::Receiver<Result<Value, FormBridgeError>>>>,
        ask_sender: Mutex<Option<tokio::sync::oneshot::Sender<Result<Value, FormBridgeError>>>>,
    }

    impl FakeFormBridge {
        fn new() -> Arc<Self> {
            let (tx, rx) = tokio::sync::oneshot::channel();
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                ask_receiver: Mutex::new(Some(rx)),
                ask_sender: Mutex::new(Some(tx)),
            })
        }

        fn record(&self, method: &str, payload: Value) {
            self.calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((method.to_string(), payload));
        }

        fn resolve_ask(&self, result: Result<Value, FormBridgeError>) {
            if let Some(tx) = self
                .ask_sender
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                let _ = tx.send(result);
            }
        }

        fn calls(&self) -> Vec<(String, Value)> {
            self.calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }

        fn call(&self, method: &str) -> Option<Value> {
            self.calls()
                .into_iter()
                .find(|(name, _)| name == method)
                .map(|(_, payload)| payload)
        }

        fn calls_of(&self, method: &str) -> Vec<Value> {
            self.calls()
                .into_iter()
                .filter(|(name, _)| name == method)
                .map(|(_, payload)| payload)
                .collect()
        }
    }

    fn fake_form_info() -> Value {
        json!({
            "id": "frm_1",
            "sessionID": "ses-1",
            "title": "Deploy",
            "metadata": {"source": "plugin"},
            "fields": [{"key": "name", "type": "string", "required": true}],
        })
    }

    impl FormBridge for FakeFormBridge {
        fn create<'a>(&'a self, input: Value) -> FormBridgeFuture<'a, Value> {
            self.record("create", input.clone());
            let id = input
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("frm_1")
                .to_string();
            let fields = input.get("fields").cloned().unwrap_or_else(|| json!([]));
            let mut info = json!({
                "id": id,
                "sessionID": input["sessionID"],
                "title": input["title"],
                "fields": fields,
            });
            if let Some(metadata) = input.get("metadata")
                && !metadata.is_null()
            {
                info["metadata"] = metadata.clone();
            }
            Box::pin(async move { Ok(info) })
        }

        fn ask<'a>(
            &'a self,
            input: Value,
            cancel: CancellationToken,
        ) -> FormBridgeFuture<'a, Value> {
            self.record("ask", input);
            let receiver = self
                .ask_receiver
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            Box::pin(async move {
                let Some(receiver) = receiver else {
                    return Err(FormBridgeError::new(
                        "Form.Error",
                        "ask called more than once",
                    ));
                };
                tokio::select! {
                    outcome = receiver => outcome.unwrap_or_else(|_| {
                        Err(FormBridgeError::new("Form.Error", "ask channel closed"))
                    }),
                    _ = cancel.cancelled() => Err(FormBridgeError::new(
                        "Form.InterruptedError",
                        "Form ask interrupted",
                    )),
                }
            })
        }

        fn get<'a>(&'a self, id: &'a str) -> FormBridgeFuture<'a, Value> {
            self.record("get", json!({"id": id}));
            let id = id.to_string();
            Box::pin(async move {
                if id != "frm_1" {
                    return Err(FormBridgeError::new(
                        "Form.NotFoundError",
                        format!("Form not found: {id}"),
                    )
                    .with_id(id));
                }
                let mut detail = fake_form_info();
                detail["state"] = json!({"status": "pending"});
                Ok(detail)
            })
        }

        fn state<'a>(&'a self, id: &'a str) -> FormBridgeFuture<'a, Value> {
            self.record("state", json!({"id": id}));
            Box::pin(async move { Ok(json!({"status": "pending"})) })
        }

        fn list<'a>(&'a self, session_id: Option<&'a str>) -> FormBridgeFuture<'a, Value> {
            self.record("list", json!({"sessionID": session_id}));
            let session_id = session_id.map(str::to_string);
            Box::pin(async move {
                if session_id.as_deref() == Some("ses-1") {
                    Ok(json!([fake_form_info()]))
                } else {
                    Ok(json!([]))
                }
            })
        }

        fn reply<'a>(&'a self, id: &'a str, answer: Value) -> FormBridgeFuture<'a, Value> {
            self.record("reply", json!({"id": id, "answer": answer}));
            let id = id.to_string();
            let valid = answer.get("name").and_then(Value::as_str) == Some("Ada");
            Box::pin(async move {
                if valid {
                    return Ok(Value::Null);
                }
                let key = answer
                    .as_object()
                    .and_then(|object| object.keys().next())
                    .cloned()
                    .unwrap_or_else(|| "name".to_string());
                let message = if key == "name" {
                    "Missing required form field: name".to_string()
                } else {
                    format!("Unknown form field: {key}")
                };
                Err(FormBridgeError::new("Form.InvalidAnswerError", message).with_id(id))
            })
        }

        fn cancel<'a>(
            &'a self,
            id: &'a str,
            message: Option<&'a str>,
        ) -> FormBridgeFuture<'a, Value> {
            self.record("cancel", json!({"id": id, "message": message}));
            Box::pin(async move { Ok(Value::Null) })
        }
    }

    async fn wait_for_bridge_call(bridge: &FakeFormBridge, method: &str) {
        for _ in 0..400 {
            if bridge.calls().iter().any(|(name, _)| name == method) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("fake form bridge did not receive {method}");
    }

    #[tokio::test]
    async fn form_bridge_plugin_calls_session_form_methods() {
        let _guard = FORM_BRIDGE_TEST_LOCK.lock().await;
        let _reset = FormBridgeReset;
        let bridge = FakeFormBridge::new();
        set_form_bridge(Some(bridge.clone()));
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            r#"
export default {
  id: "acme.forms-flow",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "form_ops",
        description: "Form ops",
        input: { type: "object" },
        execute: async () => {
          const fields = [{ key: "name", type: "string", required: true }];
          const created = await ctx.session.form.create({
            sessionID: "ses-1",
            title: "Deploy",
            metadata: { source: "plugin" },
            fields,
          });
          const listed = await ctx.session.form.list({ sessionID: "ses-1" });
          const detail = await ctx.session.form.get({ sessionID: "ses-1", formID: created.id });
          const foreign = await ctx.session.form.get({ sessionID: "other", formID: created.id }).then(
            (value) => ({ ok: true, value }),
            (error) => ({ ok: false, tag: error._tag, id: error.id, message: error.message }),
          );
          const missing = await ctx.session.form.get({ sessionID: "ses-1", formID: "frm_missing" }).then(
            (value) => ({ ok: true, value }),
            (error) => ({ ok: false, tag: error._tag, id: error.id, message: error.message }),
          );
          const invalid = await ctx.session.form.reply({
            sessionID: "ses-1",
            formID: created.id,
            answer: { nope: "x" },
          }).then(
            () => ({ ok: true }),
            (error) => ({ ok: false, tag: error._tag, id: error.id, message: error.message }),
          );
          const replied = await ctx.session.form.reply({
            sessionID: "ses-1",
            formID: created.id,
            answer: { name: "Ada" },
          });
          const cancelled = await ctx.session.form.cancel({
            sessionID: "ses-1",
            formID: created.id,
            message: "Not needed",
          });
          let sessionFallback = null;
          try { ctx.session.list(); } catch (error) { sessionFallback = error.message; }
          return {
            content: JSON.stringify({
              created,
              listed,
              detail,
              foreign,
              missing,
              invalid,
              repliedUndefined: replied === undefined,
              cancelledUndefined: cancelled === undefined,
              sessionFallback,
              topLevelFormAbsent: ctx.form === undefined,
            }),
          };
        },
      });
    });
  },
};
"#,
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load form plugin");
        activate(&loaded);
        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-forms",
            std::sync::Arc::new(stark_tools::QuestionBroker::default()),
        );
        let outcome = stark_tools::dispatch("form_ops", &json!({}), &ctx).await;
        stark_tools::unregister_plugin_tools("acme.forms-flow");
        assert!(!outcome.is_error, "{outcome:?}");
        let parsed: Value = serde_json::from_str(&outcome.content).expect("form ops json");
        assert_eq!(parsed["created"]["id"], "frm_1");
        assert_eq!(parsed["created"]["sessionID"], "ses-1");
        assert_eq!(parsed["created"]["metadata"]["source"], "plugin");
        assert_eq!(parsed["listed"][0]["id"], "frm_1");
        assert_eq!(parsed["detail"]["state"]["status"], "pending");
        assert_eq!(parsed["foreign"]["ok"], false);
        assert_eq!(parsed["foreign"]["tag"], "Form.NotFoundError");
        assert_eq!(parsed["foreign"]["id"], "frm_1");
        assert_eq!(parsed["missing"]["ok"], false);
        assert_eq!(parsed["missing"]["tag"], "Form.NotFoundError");
        assert_eq!(parsed["missing"]["id"], "frm_missing");
        assert_eq!(parsed["invalid"]["ok"], false);
        assert_eq!(parsed["invalid"]["tag"], "Form.InvalidAnswerError");
        assert_eq!(parsed["invalid"]["id"], "frm_1");
        assert!(
            parsed["invalid"]["message"]
                .as_str()
                .unwrap()
                .contains("Unknown form field: nope"),
            "{parsed}"
        );
        assert_eq!(parsed["repliedUndefined"], true);
        assert_eq!(parsed["cancelledUndefined"], true);
        assert_eq!(
            parsed["sessionFallback"],
            "ctx.session.list is not available in the Stark JS host yet"
        );
        assert_eq!(parsed["topLevelFormAbsent"], true);

        let create_call = bridge.call("create").expect("create call");
        assert_eq!(create_call["sessionID"], "ses-1");
        assert_eq!(create_call["title"], "Deploy");
        assert_eq!(create_call["metadata"]["source"], "plugin");
        assert_eq!(create_call["fields"][0]["key"], "name");
        assert!(create_call.get("id").is_none(), "{create_call}");
        let list_call = bridge.call("list").expect("list call");
        assert_eq!(list_call["sessionID"], "ses-1");
        let reply_calls = bridge.calls_of("reply");
        assert!(
            reply_calls
                .iter()
                .any(|call| call["answer"]["name"] == "Ada"),
            "{reply_calls:?}"
        );
        assert!(
            reply_calls.iter().any(|call| call["answer"]["nope"] == "x"),
            "{reply_calls:?}"
        );
        let cancel_call = bridge.call("cancel").expect("cancel call");
        assert_eq!(cancel_call["id"], "frm_1");
        assert_eq!(cancel_call["message"], "Not needed");
        assert!(bridge.calls_of("get").len() >= 2);
    }

    #[tokio::test]
    async fn form_ask_resolves_from_pending_promise_pump() {
        let _guard = FORM_BRIDGE_TEST_LOCK.lock().await;
        let _reset = FormBridgeReset;
        let bridge = FakeFormBridge::new();
        set_form_bridge(Some(bridge.clone()));
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            r#"
export default {
  id: "acme.forms-ask",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "ask_form",
        description: "Ask form",
        input: { type: "object" },
        execute: async () => {
          try {
            const state = await ctx.session.form.ask({
              id: "frm_ask",
              sessionID: "ses-1",
              title: "Who?",
              fields: [{ key: "name", type: "string", required: true }],
            });
            return { content: JSON.stringify({ ok: true, state }) };
          } catch (error) {
            return {
              content: JSON.stringify({
                ok: false,
                tag: error._tag,
                id: error.id,
                field: error.field,
                message: error.message,
              }),
            };
          }
        },
      });
    });
  },
};
"#,
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load ask plugin");
        activate(&loaded);
        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-forms-ask",
            std::sync::Arc::new(stark_tools::QuestionBroker::default()),
        );
        let resolver_bridge = bridge.clone();
        let resolver = tokio::spawn(async move {
            wait_for_bridge_call(&resolver_bridge, "ask").await;
            resolver_bridge.resolve_ask(Ok(json!({
                "status": "answered",
                "answer": {"name": "Ada"},
            })));
        });
        let outcome = stark_tools::dispatch("ask_form", &json!({}), &ctx).await;
        resolver.await.unwrap();
        stark_tools::unregister_plugin_tools("acme.forms-ask");
        assert!(!outcome.is_error, "{outcome:?}");
        let parsed: Value = serde_json::from_str(&outcome.content).unwrap();
        assert_eq!(parsed["ok"], true, "{parsed}");
        assert_eq!(parsed["state"]["status"], "answered");
        assert_eq!(parsed["state"]["answer"]["name"], "Ada");
        let ask_call = bridge.call("ask").expect("ask call");
        assert_eq!(ask_call["id"], "frm_ask");
        assert_eq!(ask_call["sessionID"], "ses-1");
        assert_eq!(ask_call["title"], "Who?");
        assert_eq!(ask_call["fields"][0]["key"], "name");
    }

    #[tokio::test]
    async fn form_ask_rejects_with_bridge_error() {
        let _guard = FORM_BRIDGE_TEST_LOCK.lock().await;
        let _reset = FormBridgeReset;
        let bridge = FakeFormBridge::new();
        set_form_bridge(Some(bridge.clone()));
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            r#"
export default {
  id: "acme.forms-ask-reject",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "ask_form_reject",
        description: "Ask form",
        input: { type: "object" },
        execute: async () => {
          try {
            const state = await ctx.session.form.ask({
              sessionID: "ses-1",
              title: "Bad",
              fields: [],
            });
            return { content: JSON.stringify({ ok: true, state }) };
          } catch (error) {
            return {
              content: JSON.stringify({
                ok: false,
                tag: error._tag,
                field: error.field,
                message: error.message,
              }),
            };
          }
        },
      });
    });
  },
};
"#,
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load reject plugin");
        activate(&loaded);
        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-forms-ask-reject",
            std::sync::Arc::new(stark_tools::QuestionBroker::default()),
        );
        let resolver_bridge = bridge.clone();
        let resolver = tokio::spawn(async move {
            wait_for_bridge_call(&resolver_bridge, "ask").await;
            resolver_bridge.resolve_ask(Err(FormBridgeError::new(
                "Form.InvalidFormError",
                "Form must have at least one field",
            )
            .with_field("fields")));
        });
        let outcome = stark_tools::dispatch("ask_form_reject", &json!({}), &ctx).await;
        resolver.await.unwrap();
        stark_tools::unregister_plugin_tools("acme.forms-ask-reject");
        assert!(!outcome.is_error, "{outcome:?}");
        let parsed: Value = serde_json::from_str(&outcome.content).unwrap();
        assert_eq!(parsed["ok"], false, "{parsed}");
        assert_eq!(parsed["tag"], "Form.InvalidFormError");
        assert_eq!(parsed["field"], "fields");
        assert_eq!(parsed["message"], "Form must have at least one field");
    }

    #[tokio::test]
    async fn form_ask_cancels_on_plugin_cleanup() {
        let _guard = FORM_BRIDGE_TEST_LOCK.lock().await;
        let _reset = FormBridgeReset;
        let bridge = FakeFormBridge::new();
        set_form_bridge(Some(bridge.clone()));
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            r#"
export default {
  id: "acme.forms-ask-cancel",
  async setup(ctx) {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "ask_form_cancel",
        description: "Ask form",
        input: { type: "object" },
        execute: async () => {
          try {
            const state = await ctx.session.form.ask({
              sessionID: "ses-1",
              title: "Cancelled",
              fields: [{ key: "name", type: "string", required: true }],
            });
            return { content: JSON.stringify({ ok: true, state }) };
          } catch (error) {
            return {
              content: JSON.stringify({
                ok: false,
                tag: error._tag,
                message: error.message,
              }),
            };
          }
        },
      });
    });
  },
};
"#,
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load cancel plugin");
        activate(&loaded);
        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-forms-ask-cancel",
            std::sync::Arc::new(stark_tools::QuestionBroker::default()),
        );
        let cleanup_instance = loaded.instance.clone();
        let cleanup_bridge = bridge.clone();
        let resolver = tokio::spawn(async move {
            wait_for_bridge_call(&cleanup_bridge, "ask").await;
            cleanup_instance.run_cleanup();
        });
        let outcome = stark_tools::dispatch("ask_form_cancel", &json!({}), &ctx).await;
        resolver.await.unwrap();
        stark_tools::unregister_plugin_tools("acme.forms-ask-cancel");
        assert!(!outcome.is_error, "{outcome:?}");
        let parsed: Value = serde_json::from_str(&outcome.content).unwrap();
        assert_eq!(parsed["ok"], false, "{parsed}");
        assert_eq!(parsed["tag"], "Form.InterruptedError");
        assert_eq!(parsed["message"], "Form ask interrupted");
    }

    #[tokio::test]
    async fn tool_context_reports_ids_and_progress_deltas() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            r#"export default {
  id: "acme.ctx-progress",
  setup: async (ctx) => {
    await ctx.tool.transform((editor) => editor.add({
      name: "echo_ctx",
      description: "Echo context",
      input: { type: "object" },
      execute: async (input, context) => {
        await context.progress({ stage: "one", count: 1 });
        await context.progress({ stage: "two" });
        let invalid = null;
        try { globalThis.__starkHost.progress("{"); } catch (error) { invalid = String((error && error.message) || error); }
        return {
          content: JSON.stringify({
            sessionID: context.sessionID,
            agent: context.agent,
            messageID: context.messageID,
            id: context.id,
            cwd: context.cwd,
            codemode: context.codemode,
            invalid,
          }),
        };
      },
    }));
  },
};
"#,
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load progress plugin");
        activate(&loaded);
        let deltas: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = deltas.clone();
        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-progress",
            Arc::new(stark_tools::QuestionBroker::default()),
        )
        .with_call_source("msg_abc", "call_xyz")
        .with_code_delta(Arc::new(move |delta| {
            captured
                .lock()
                .unwrap()
                .push(serde_json::to_value(&delta).unwrap());
        }));
        let outcome = stark_tools::dispatch("echo_ctx", &json!({"x": 1}), &ctx).await;
        stark_tools::unregister_plugin_tools("acme.ctx-progress");
        assert!(!outcome.is_error, "{outcome:?}");
        let parsed: Value = serde_json::from_str(&outcome.content).unwrap();
        assert_eq!(parsed["sessionID"], "chat-progress");
        assert_eq!(parsed["agent"], "build");
        assert_eq!(parsed["messageID"], "msg_abc");
        assert_eq!(parsed["id"], "call_xyz");
        assert_eq!(parsed["codemode"], false);
        assert!(
            parsed["invalid"]
                .as_str()
                .unwrap_or_default()
                .contains("progress metadata must be valid JSON"),
            "{parsed}"
        );
        let deltas = deltas.lock().unwrap().clone();
        let progress: Vec<&Value> = deltas
            .iter()
            .filter(|delta| delta["kind"] == "tool_progress")
            .collect();
        assert_eq!(progress.len(), 2, "{deltas:?}");
        assert_eq!(progress[0]["tool"], "echo_ctx");
        assert_eq!(progress[0]["metadata"]["stage"], "one");
        assert_eq!(progress[0]["metadata"]["count"], 1);
        assert_eq!(progress[1]["tool"], "echo_ctx");
        assert_eq!(progress[1]["metadata"]["stage"], "two");
    }

    #[tokio::test]
    async fn tool_context_signal_aborts_and_dispatches_listeners() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            r#"export default {
  id: "acme.ctx-abort",
  setup: async (ctx) => {
    await ctx.tool.transform((editor) => editor.add({
      name: "wait_abort",
      description: "Wait for abort",
      input: { type: "object" },
      execute: async (input, context) => {
        const events = [];
        const removed = () => events.push("removed");
        context.signal.addEventListener("abort", removed);
        context.signal.removeEventListener("abort", removed);
        const abortedAtStart = context.signal.aborted;
        await new Promise((resolve) => {
          context.signal.addEventListener("abort", (event) => {
            events.push(event.type);
            resolve();
          });
        });
        return {
          content: JSON.stringify({
            abortedAtStart,
            abortedAfter: context.signal.aborted,
            events,
          }),
        };
      },
    }));
  },
};
"#,
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load abort plugin");
        activate(&loaded);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-abort",
            Arc::new(stark_tools::QuestionBroker::default()),
        )
        .with_cancel(cancel);
        let outcome = stark_tools::dispatch("wait_abort", &json!({}), &ctx).await;
        stark_tools::unregister_plugin_tools("acme.ctx-abort");
        assert!(!outcome.is_error, "{outcome:?}");
        let parsed: Value = serde_json::from_str(&outcome.content).unwrap();
        assert_eq!(parsed["abortedAtStart"], true, "{parsed}");
        assert_eq!(parsed["abortedAfter"], true, "{parsed}");
        assert_eq!(parsed["events"], json!(["abort"]), "{parsed}");
    }

    #[tokio::test]
    async fn tool_cancel_cancels_pending_form_ask_and_dispatches_abort() {
        let _guard = FORM_BRIDGE_TEST_LOCK.lock().await;
        let _reset = FormBridgeReset;
        let bridge = FakeFormBridge::new();
        set_form_bridge(Some(bridge.clone()));
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            r#"export default {
  id: "acme.ctx-cancel-ask",
  setup: async (ctx) => {
    await ctx.tool.transform((editor) => editor.add({
      name: "ask_until_cancel",
      description: "Ask and cancel",
      input: { type: "object" },
      execute: async (input, context) => {
        const events = [];
        context.signal.addEventListener("abort", (event) => events.push(event.type));
        try {
          await ctx.session.form.ask({
            sessionID: "ses-1",
            title: "Cancelled",
            fields: [{ key: "name", type: "string", required: true }],
          });
          return { content: JSON.stringify({ ok: true, events }) };
        } catch (error) {
          return {
            content: JSON.stringify({
              ok: false,
              tag: error._tag,
              message: error.message,
              aborted: context.signal.aborted,
              events,
            }),
          };
        }
      },
    }));
  },
};
"#,
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load cancel ask plugin");
        activate(&loaded);
        let cancel = CancellationToken::new();
        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-cancel-ask",
            Arc::new(stark_tools::QuestionBroker::default()),
        )
        .with_cancel(cancel.clone());
        let bridge_wait = bridge.clone();
        let canceller = tokio::spawn(async move {
            wait_for_bridge_call(&bridge_wait, "ask").await;
            cancel.cancel();
        });
        let outcome = stark_tools::dispatch("ask_until_cancel", &json!({}), &ctx).await;
        canceller.await.unwrap();
        stark_tools::unregister_plugin_tools("acme.ctx-cancel-ask");
        assert!(!outcome.is_error, "{outcome:?}");
        let parsed: Value = serde_json::from_str(&outcome.content).unwrap();
        assert_eq!(parsed["ok"], false, "{parsed}");
        assert_eq!(parsed["tag"], "Form.InterruptedError", "{parsed}");
        assert_eq!(parsed["aborted"], true, "{parsed}");
        assert_eq!(parsed["events"], json!(["abort"]), "{parsed}");
    }

    #[tokio::test]
    async fn tool_reload_replays_transforms_and_restores_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            r#"export default {
  id: "acme.ctx-reload",
  setup: async (ctx) => {
    let version = 1;
    await ctx.tool.transform((editor) => {
      if (globalThis.__starkReloadFail) throw new Error("reload-boom");
      editor.add({
        name: "reload_probe",
        description: "Reload probe",
        input: { type: "object" },
        execute: async (input) => {
          if (input.bump) {
            version += 1;
            await ctx.tool.reload();
          }
          if (input.failReload) {
            globalThis.__starkReloadFail = true;
            try {
              await ctx.tool.reload();
              return { content: "unexpected" };
            } catch (error) {
              return { content: "fail:" + String((error && error.message) || error) + ":v" + version };
            }
          }
          return { content: "v" + version };
        },
      });
      if (version >= 2) {
        editor.add({
          name: "reload_extra",
          description: "Reload extra",
          input: { type: "object" },
          execute: async () => ({ content: "extra:v" + version }),
        });
      }
    });
  },
};
"#,
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load reload plugin");
        activate(&loaded);
        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-reload",
            Arc::new(stark_tools::QuestionBroker::default()),
        );
        let first = stark_tools::dispatch("reload_probe", &json!({}), &ctx).await;
        assert_eq!(first.content, "v1", "{first:?}");
        let bumped = stark_tools::dispatch("reload_probe", &json!({"bump": true}), &ctx).await;
        assert_eq!(bumped.content, "v2", "{bumped:?}");
        let second = stark_tools::dispatch("reload_probe", &json!({}), &ctx).await;
        assert_eq!(second.content, "v2", "{second:?}");
        let extra = stark_tools::dispatch("reload_extra", &json!({}), &ctx).await;
        assert!(!extra.is_error, "{extra:?}");
        assert_eq!(extra.content, "extra:v2", "{extra:?}");
        let failed =
            stark_tools::dispatch("reload_probe", &json!({"failReload": true}), &ctx).await;
        assert!(!failed.is_error, "{failed:?}");
        assert!(
            failed.content.starts_with("fail:") && failed.content.contains("reload-boom"),
            "{failed:?}"
        );
        let still = stark_tools::dispatch("reload_probe", &json!({}), &ctx).await;
        assert_eq!(still.content, "v2", "{still:?}");
        stark_tools::unregister_plugin_tools("acme.ctx-reload");
    }

    static CTX_BRIDGE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    struct ContextBridgeReset;
    impl Drop for ContextBridgeReset {
        fn drop(&mut self) {
            set_context_bridge(None);
        }
    }

    struct FakeContextBridge {
        calls: Mutex<Vec<(String, String, Value)>>,
    }

    impl FakeContextBridge {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
            })
        }

        fn calls(&self) -> Vec<(String, String, Value)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ContextBridge for FakeContextBridge {
        fn call<'a>(
            &'a self,
            domain: &'a str,
            method: &'a str,
            input: Value,
            _cancel: CancellationToken,
        ) -> ContextBridgeFuture<'a, Value> {
            self.calls.lock().unwrap().push((
                domain.to_string(),
                method.to_string(),
                input.clone(),
            ));
            let domain = domain.to_string();
            let method = method.to_string();
            Box::pin(async move {
                match (domain.as_str(), method.as_str()) {
                    ("permission", "list") => Ok(json!([{
                        "id": "per_1",
                        "sessionID": "ses-1",
                        "action": "edit",
                        "resources": ["a.txt"],
                    }])),
                    ("permission", "get") => Ok(json!({
                        "id": "per_1",
                        "sessionID": "ses-1",
                        "action": "edit",
                        "resources": ["a.txt"],
                    })),
                    ("permission", "reply") => Ok(Value::Null),
                    ("permission", "assert") => {
                        if input["action"] == "edit" {
                            Err(FormBridgeError::new(
                                "Permission.BlockedError",
                                "Permission denied: edit",
                            ))
                        } else {
                            Ok(Value::Null)
                        }
                    }
                    ("credential", "activate") => {
                        if input["credentialID"] == "cred_1" {
                            Ok(Value::Null)
                        } else {
                            Err(FormBridgeError::new(
                                "CredentialNotFoundError",
                                format!("credential not found: {}", input["credentialID"]),
                            ))
                        }
                    }
                    ("agent", "list") => Ok(json!([{
                        "id": "build",
                        "name": "Build",
                        "request": {},
                        "mode": "primary",
                        "hidden": false,
                        "permissions": [],
                    }])),
                    ("agent", "get") => Ok(json!({
                        "id": input["agentID"],
                        "name": "Build",
                        "request": {},
                        "mode": "primary",
                        "hidden": false,
                        "permissions": [],
                    })),
                    ("model", "list") => Ok(json!([{
                        "id": "m1",
                        "modelID": "m1",
                        "providerID": "p1",
                        "type": "chat",
                        "name": "M1",
                    }])),
                    ("model", "default") => Ok(json!({
                        "id": "m1",
                        "modelID": "m1",
                        "providerID": "p1",
                        "type": "chat",
                        "name": "M1",
                    })),
                    ("provider", "list") => Ok(json!([{
                        "id": "p1",
                        "name": "P1",
                        "activation": "auto",
                        "package": "",
                    }])),
                    ("provider", "get") => Ok(json!({
                        "id": input["providerID"],
                        "name": "P1",
                        "activation": "auto",
                        "package": "",
                    })),
                    ("mcp", "list") => Ok(json!([{
                        "name": "srv",
                        "status": {"status": "connected"},
                    }])),
                    ("reference", "list") => Ok(json!([{
                        "name": "docs",
                        "path": "/tmp/docs",
                        "source": {"type": "local", "path": "/tmp/docs"},
                    }])),
                    _ => Err(FormBridgeError::new(
                        "InvalidRequestError",
                        format!("unknown {domain}.{method}"),
                    )),
                }
            })
        }
    }

    #[tokio::test]
    async fn ctx_domains_bridge_and_explicit_stubs() {
        let _guard = CTX_BRIDGE_TEST_LOCK.lock().await;
        let _reset = ContextBridgeReset;
        let bridge = FakeContextBridge::new();
        set_context_bridge(Some(bridge.clone()));
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            r#"export default {
  id: "acme.ctx-domains",
  setup: async (ctx) => {
    await ctx.tool.transform((editor) => editor.add({
      name: "domain_ops",
      description: "Domain ops",
      input: { type: "object" },
      execute: async () => {
        const capture = async (fn) => {
          try { return { ok: true, value: await fn() }; }
          catch (error) { return { ok: false, tag: error && error._tag, message: String((error && error.message) || error) }; }
        };
        const replyResult = await ctx.permission.reply({
          sessionID: "ses-1",
          requestID: "per_1",
          decision: "once",
        });
        const credentialResult = await ctx.credential.activate({ credentialID: "cred_1" });
        const result = {
          app: ctx.app,
          permissionList: await ctx.permission.list({ sessionID: "ses-1" }),
          permissionGet: await ctx.permission.get({ sessionID: "ses-1", requestID: "per_1" }),
          replyUndefined: replyResult === undefined,
          assertOk: await capture(() => ctx.permission.assert({
            sessionID: "ses-1",
            action: "shell",
            resources: ["ls"],
          })),
          assertBlocked: await capture(() => ctx.permission.assert({
            sessionID: "ses-1",
            action: "edit",
            resources: ["a.txt"],
          })),
          credentialUndefined: credentialResult === undefined,
          credentialMissing: await capture(() => ctx.credential.activate({ credentialID: "missing" })),
          agentList: await ctx.agent.list(),
          agentGet: await ctx.agent.get({ agentID: "build" }),
          modelList: await ctx.model.list(),
          modelDefault: await ctx.model.default(),
          providerList: await ctx.provider.list(),
          providerGet: await ctx.provider.get({ providerID: "p1" }),
          mcpList: await ctx.mcp.list(),
          referenceList: await ctx.reference.list(),
          permissionHook: await capture(async () => ctx.permission.hook("evaluate", () => {})),
          agentTransform: await capture(async () => ctx.agent.transform(() => {})),
          credentialList: await capture(async () => ctx.credential.list()),
          mcpResource: await capture(async () => ctx.mcp.resource.catalog()),
        };
        return { content: JSON.stringify(result) };
      },
    }));
  },
};
"#,
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load domain plugin");
        activate(&loaded);
        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-domains",
            Arc::new(stark_tools::QuestionBroker::default()),
        );
        let outcome = stark_tools::dispatch("domain_ops", &json!({}), &ctx).await;
        stark_tools::unregister_plugin_tools("acme.ctx-domains");
        assert!(!outcome.is_error, "{outcome:?}");
        let parsed: Value = serde_json::from_str(&outcome.content).unwrap();
        assert_eq!(parsed["app"]["name"], "stark");
        assert_eq!(parsed["app"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(parsed["app"]["channel"], stark_config::flags::channel());
        assert_eq!(parsed["permissionList"][0]["id"], "per_1");
        assert_eq!(parsed["permissionGet"]["id"], "per_1");
        assert_eq!(parsed["replyUndefined"], true);
        assert_eq!(parsed["assertOk"]["ok"], true);
        assert_eq!(parsed["assertBlocked"]["ok"], false);
        assert_eq!(parsed["assertBlocked"]["tag"], "Permission.BlockedError");
        assert!(
            parsed["assertBlocked"]["message"]
                .as_str()
                .unwrap()
                .contains("Permission denied: edit"),
            "{parsed}"
        );
        assert_eq!(parsed["credentialUndefined"], true);
        assert_eq!(parsed["credentialMissing"]["ok"], false);
        assert_eq!(
            parsed["credentialMissing"]["tag"],
            "CredentialNotFoundError"
        );
        assert_eq!(parsed["agentList"]["data"][0]["id"], "build");
        assert!(parsed["agentList"]["location"]["directory"].is_string());
        assert_eq!(parsed["agentGet"]["data"]["id"], "build");
        assert_eq!(parsed["modelList"]["data"][0]["modelID"], "m1");
        assert_eq!(parsed["modelDefault"]["data"]["id"], "m1");
        assert_eq!(parsed["providerList"]["data"][0]["id"], "p1");
        assert_eq!(parsed["providerGet"]["data"]["id"], "p1");
        assert_eq!(parsed["mcpList"]["data"][0]["name"], "srv");
        assert_eq!(parsed["referenceList"]["data"][0]["name"], "docs");
        for key in [
            "permissionHook",
            "agentTransform",
            "credentialList",
            "mcpResource",
        ] {
            assert_eq!(parsed[key]["ok"], false, "{key}: {parsed}");
            assert!(
                parsed[key]["message"]
                    .as_str()
                    .unwrap()
                    .contains("not available in the Stark JS host yet"),
                "{key}: {parsed}"
            );
        }
        let calls = bridge.calls();
        assert!(
            calls.iter().any(|(domain, method, input)| {
                domain == "permission"
                    && method == "reply"
                    && input["requestID"] == "per_1"
                    && input["decision"] == "once"
            }),
            "{calls:?}"
        );
        assert!(
            calls.iter().any(|(domain, method, input)| {
                domain == "credential" && method == "activate" && input["credentialID"] == "cred_1"
            }),
            "{calls:?}"
        );
        assert!(
            calls.iter().any(|(domain, method, input)| {
                domain == "permission"
                    && method == "assert"
                    && input["action"] == "shell"
                    && input["resources"][0] == "ls"
            }),
            "{calls:?}"
        );
    }

    #[tokio::test]
    async fn skill_domain_lists_discovered_skills_and_stubs_unsupported() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join(".agents").join("skills").join("demo");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo\ndescription: Demo skill\n---\n\n# Demo\nBody\n",
        )
        .unwrap();
        let entry = dir.path().join("p.js");
        std::fs::write(
            &entry,
            r#"export default {
  id: "acme.ctx-skill",
  setup: async (ctx) => {
    await ctx.tool.transform((editor) => editor.add({
      name: "skill_ops",
      description: "Skill ops",
      input: { type: "object" },
      execute: async () => {
        const listed = await ctx.skill.list();
        let transformMessage = null;
        try { await ctx.skill.transform(() => {}); }
        catch (error) { transformMessage = String((error && error.message) || error); }
        return { content: JSON.stringify({ listed, transformMessage }) };
      },
    }));
  },
};
"#,
        )
        .unwrap();
        let loaded = load_local(&target_for(dir.path(), entry)).expect("load skill plugin");
        activate(&loaded);
        let ctx = stark_tools::ToolContext::new(
            dir.path().to_path_buf(),
            "chat-skill",
            Arc::new(stark_tools::QuestionBroker::default()),
        );
        let outcome = stark_tools::dispatch("skill_ops", &json!({}), &ctx).await;
        stark_tools::unregister_plugin_tools("acme.ctx-skill");
        assert!(!outcome.is_error, "{outcome:?}");
        let parsed: Value = serde_json::from_str(&outcome.content).unwrap();
        assert!(
            parsed["listed"]["location"]["directory"].is_string(),
            "{parsed}"
        );
        let data = parsed["listed"]["data"].as_array().expect("skill data");
        let demo = data
            .iter()
            .find(|entry| entry["id"] == "demo")
            .unwrap_or_else(|| panic!("demo skill missing: {data:?}"));
        assert_eq!(demo["name"], "demo");
        assert_eq!(demo["description"], "Demo skill");
        assert!(
            demo["path"]
                .as_str()
                .unwrap_or_default()
                .ends_with("SKILL.md"),
            "{demo}"
        );
        assert_eq!(demo["content"], "# Demo\nBody", "{demo}");
        assert!(
            parsed["transformMessage"]
                .as_str()
                .unwrap_or_default()
                .contains("not available in the Stark JS host yet"),
            "{parsed}"
        );
    }
}
