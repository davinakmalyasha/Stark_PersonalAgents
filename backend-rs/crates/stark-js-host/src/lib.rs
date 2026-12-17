//! Stark JS plugin host (Phase 11).
//!
//! Embeds QuickJS (via `rquickjs`) and loads external promise-style
//! plugins (`export default { id, setup }`, upstream
//! `@opencode/plugin/promise` shape) discovered by
//! `stark-server`'s plugin inventory. A plugin's `setup(ctx)` runs
//! against a host context with a real `tool` domain
//! (`transform`/`list`/`hook`), `storage`, `options`, and `location`;
//! other upstream domains are explicit throwing stubs. Registered
//! tools join the `stark-tools` dynamic-tool registry so they are
//! advertised to models and dispatch like built-ins.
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

mod ts_strip;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rquickjs::{
    Ctx, Error as JsError, Function, Module, Object, Promise, Result as JsResult, Runtime,
    Value as JsValue,
    loader::{ImportAttributes, Loader, Resolver},
};
use rquickjs_core as rquickjs;
use serde_json::{Value, json};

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
    /// Tool definitions collected during setup; registered into the
    /// dynamic registry by `activate` (after the inventory's
    /// duplicate-id check, so a duplicate never clobbers the
    /// listed-active plugin's tools).
    pub(crate) defs: Vec<stark_tools::DynamicToolDef>,
    pub(crate) before_hooks: usize,
    pub(crate) after_hooks: usize,
    pub(crate) overrides: Vec<(String, stark_tools::OverrideMeta)>,
    pub(crate) removed: Vec<String>,
    pub(crate) namespaces: Vec<(String, String)>,
}

struct InstanceState {
    // The Context owns a clone of the Runtime handle internally, so
    // no separate runtime field is needed to keep it alive.
    context: rquickjs::Context,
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
    /// This instance's plugin id (set after setup; used to reject
    /// re-entrant calls to own dynamic tools).
    plugin_id: Mutex<Option<String>>,
    /// Thread currently inside `call_promise` (re-entry guard).
    active_thread: Mutex<Option<std::thread::ThreadId>>,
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

#[derive(Default)]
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

fn settle(ctx: &Ctx, promise: &Promise) -> Result<(), String> {
    for _ in 0..100_000 {
        match promise.state() {
            rquickjs::promise::PromiseState::Resolved => return Ok(()),
            rquickjs::promise::PromiseState::Rejected => {
                // Extract the JS rejection (message + stack) instead
                // of discarding it behind a generic string.
                return match promise.result::<JsValue>() {
                    Some(Err(error)) => Err(caught_message(ctx, error)),
                    _ => Err("promise rejected".to_string()),
                };
            }
            rquickjs::promise::PromiseState::Pending => {}
        }
        if !ctx.execute_pending_job() {
            break;
        }
    }
    match promise.state() {
        rquickjs::promise::PromiseState::Resolved => Ok(()),
        rquickjs::promise::PromiseState::Rejected => match promise.result::<JsValue>() {
            Some(Err(error)) => Err(caught_message(ctx, error)),
            _ => Err("promise rejected".to_string()),
        },
        _ => Err("plugin promise did not settle".to_string()),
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
globalThis.__starkMakeToolContext = (call) => ({
  sessionID: call.sessionID || "",
  agent: call.agent || "",
  messageID: call.messageID || "",
  id: call.id || "",
  codemode: !!call.codemode,
  cwd: call.cwd || "",
  signal: { aborted: false, addEventListener() {}, removeEventListener() {} },
  progress: async () => {},
  tool: {
    call: async (name, input) => {
      const parsed = JSON.parse(
        await globalThis.__starkHost.invokeTool(name, JSON.stringify(input === undefined ? {} : input)),
      );
      if (parsed && parsed.__error !== undefined) throw new Error(String(parsed.__error));
      return parsed;
    },
  },
});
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
  const ctx = {
    app: stub("app"),
    location,
    options: options || {},
    tool: {
      transform: (callback) => Promise.resolve().then(() => callback(editor)),
      reload: async () => {},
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
    agent: stub("agent"),
    command: stub("command"),
    session: stub("session"),
    model: stub("model"),
    provider: stub("provider"),
    mcp: stub("mcp"),
    permission: stub("permission"),
    shell: stub("shell"),
    skill: stub("skill"),
    reference: stub("reference"),
    rpc: stub("rpc"),
    worktree: stub("worktree"),
    vcs: stub("vcs"),
    websearch: stub("websearch"),
    integration: stub("integration"),
    aisdk: stub("aisdk"),
    credential: stub("credential"),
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

    fn call_promise(
        &self,
        build: impl for<'js> FnOnce(&Ctx<'js>) -> JsResult<Promise<'js>>,
    ) -> Result<Value, String> {
        {
            let active = self
                .active_thread
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if *active == Some(std::thread::current().id()) {
                return Err("re-entrant plugin execution".to_string());
            }
        }
        let state = self.lock_state()?;
        *self
            .active_thread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(std::thread::current().id());
        let result = state.context.with(|ctx| -> Result<Value, String> {
            let attempt = || -> JsResult<Value> {
                let promise = build(&ctx)?;
                settle(&ctx, &promise).map_err(|message| msg_error(&ctx, &message))?;
                let value: JsValue = promise_value(&promise)?;
                js_to_json(&ctx, &value)
            };
            match attempt() {
                Ok(value) => Ok(value),
                Err(error) => Err(caught_message(&ctx, error)),
            }
        });
        *self
            .active_thread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        result
    }

    pub fn call_tool(&self, name: &str, input: Value, call: Value) -> Result<Value, String> {
        let name = name.to_string();
        self.call_promise(move |ctx| {
            ctx.globals().set("__starkArgs", json_to_js(ctx, &input)?)?;
            ctx.globals().set("__starkCall", json_to_js(ctx, &call)?)?;
            ctx.eval(format!(
                "__starkCallTool({}, globalThis.__starkArgs, globalThis.__starkCall)",
                serde_json::to_string(&name).unwrap_or_else(|_| "\"\"".into())
            ))
        })
    }

    pub fn call_override(
        &self,
        id: &str,
        input: Value,
        call: Value,
        original: stark_tools::OverrideCall,
    ) -> Result<Value, String> {
        self.override_call_stack
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(original.clone());
        let id = id.to_string();
        let result = self.call_promise(move |ctx| {
            ctx.globals().set("__starkArgs", json_to_js(ctx, &input)?)?;
            ctx.globals().set("__starkCall", json_to_js(ctx, &call)?)?;
            ctx.eval(format!(
                "__starkCallOverride({}, globalThis.__starkArgs, globalThis.__starkCall)",
                serde_json::to_string(&id).unwrap_or_else(|_| "\"\"".into())
            ))
        });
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
        plugin_id: Mutex::new(None),
        active_thread: Mutex::new(None),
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
                    install_host(ctx.clone(), &collected, &storage, &storage_file, &instance)?;
                    let _: JsValue = ctx.eval(PRELUDE)?;
                    let module_name = target.entrypoint.to_string_lossy().replace('\\', "/");
                    let module_source = std::fs::read_to_string(&target.entrypoint)
                        .map_err(|io| msg_error(&ctx, &io.to_string()))?;
                    let module_source = maybe_transpile(&module_name, module_source)
                        .map_err(|message| msg_error(&ctx, &message))?;
                    let declared =
                        Module::declare(ctx.clone(), module_name.as_str(), module_source)?;
                    let (module, promise) = declared.eval()?;
                    settle(&ctx, &promise).map_err(|message| msg_error(&ctx, &message))?;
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
                        settle(&ctx, &promise).map_err(|message| msg_error(&ctx, &message))?;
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
                            settle(&ctx, &promise).map_err(|message| msg_error(&ctx, &message))?;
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
    let collected = collected
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let mut defs = Vec::new();
    for tool in &collected.tools {
        let tool_instance = instance.clone();
        let tool_name = tool.id.clone();
        defs.push(stark_tools::DynamicToolDef {
            name: tool.id.clone(),
            description: tool.description.clone(),
            parameters: tool.parameters.clone(),
            plugin_id: plugin_id.clone(),
            codemode: tool.codemode,
            permission: tool.permission.clone(),
            output_schema: tool.output_schema.clone(),
            namespace: tool.namespace.clone(),
            handler: Arc::new(move |input, call| {
                let tool_instance = tool_instance.clone();
                let tool_name = tool_name.clone();
                Box::pin(async move {
                    // JS execution is synchronous CPU work; keep it
                    // off the async executor's worker threads.
                    match tokio::task::spawn_blocking(move || {
                        tool_instance.call_tool(&tool_name, input, call)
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

    Ok(LoadedPlugin {
        id: plugin_id.clone(),
        source_key: target.source_key.clone(),
        options: target.options.clone(),
        gui: gui.clone(),
        instance: instance.clone(),
        defs,
        before_hooks: collected.before_hooks,
        after_hooks: collected.after_hooks,
        overrides: collected.overrides.clone(),
        removed: collected.removed.clone(),
        namespaces: collected.namespaces.clone(),
    })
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
    stark_tools::register_plugin_tools(
        &plugin.id,
        plugin.defs.clone(),
        hook_handlers(
            "execute.before",
            plugin.before_hooks,
            &plugin.instance,
            &plugin.id,
        ),
        hook_handlers(
            "execute.after",
            plugin.after_hooks,
            &plugin.instance,
            &plugin.id,
        ),
    );
    // Registered after register_plugin_tools, which clears the
    // plugin's previous overrides/removals on (re)activation.
    for (tool_name, meta) in &plugin.overrides {
        let override_instance = plugin.instance.clone();
        let override_name = tool_name.clone();
        stark_tools::register_tool_override(
            tool_name,
            &plugin.id,
            meta.clone(),
            Arc::new(move |input, call, original| {
                let override_instance = override_instance.clone();
                let override_name = override_name.clone();
                Box::pin(async move {
                    match tokio::task::spawn_blocking(move || {
                        override_instance.call_override(&override_name, input, call, original)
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
    for tool_name in &plugin.removed {
        stark_tools::register_removed_tool(tool_name, &plugin.id);
    }
    for (namespace, description) in &plugin.namespaces {
        stark_tools::register_tool_namespace(namespace, description, &plugin.id);
    }
}

impl PluginInstance {
    /// Runs the plugin's setup cleanup (if it returned one), best
    /// effort — cleanup failures are logged, never propagated.
    pub fn run_cleanup(&self) {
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
                let _ = settle(&ctx, &promise);
            }
        });
    }
}

const MODULE_SHAPE_ERROR: &str =
    "Plugin must export a default definition with an id and an effect or setup function.";

fn install_host<'js>(
    ctx: Ctx<'js>,
    collected: &Arc<Mutex<Collected>>,
    storage: &Arc<Mutex<BTreeMap<String, Value>>>,
    storage_file: &Path,
    instance: &Arc<PluginInstance>,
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
            settle(&ctx, &promise).unwrap();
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
}
